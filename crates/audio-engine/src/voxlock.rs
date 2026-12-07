//! Native-only VoxLock adapter. This is a DSP-worker API, never a hardware callback API.
mod resample;

use resample::{Converter, DELAY_FRAMES_48K};
use std::{
    collections::VecDeque,
    env, fs,
    fs::OpenOptions,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::Duration,
};

const INPUT_SAMPLES: usize = 480;
const MODEL_SAMPLES: usize = 160;
const HELPER_BATCH_FRAMES: usize = 4;
const TRANSPORT_PREROLL_FRAMES: usize = 12;
const INPUT_QUEUE_FRAMES: usize = 16;
const OUTPUT_QUEUE_FRAMES: usize = 16;
const _: () = assert!(TRANSPORT_PREROLL_FRAMES <= INPUT_QUEUE_FRAMES);
const _: () = assert!(TRANSPORT_PREROLL_FRAMES <= OUTPUT_QUEUE_FRAMES);
const START_TIMEOUT: Duration = Duration::from_secs(12);
// This detects a stalled pipe/process, not a per-callback performance target. Device-paced
// benchmark checks remain separate so an overloaded host cannot turn one slow batch into a
// spurious process failure.
const FRAME_TIMEOUT: Duration = Duration::from_millis(250);
const RESET_TIMEOUT: Duration = Duration::from_secs(2);
const START_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_REFERENCE_BYTES: u64 = 2 * 1024 * 1024;
const LATENCY_FRAMES_48K: usize = 7296;
const _: () = assert!(
    (HELPER_BATCH_FRAMES - 1 + TRANSPORT_PREROLL_FRAMES) * INPUT_SAMPLES + DELAY_FRAMES_48K
        == LATENCY_FRAMES_48K
);
type ModelFrame = [f32; MODEL_SAMPLES];

// A request intentionally owns its fixed 160-sample frame: boxing it would allocate once per
// 10-ms frame on the real-time transport path.
#[allow(clippy::large_enum_variant)]
enum Request {
    Frame {
        epoch: u64,
        samples: ModelFrame,
    },
    Reset {
        done: SyncSender<Result<(), String>>,
    },
}
struct Response {
    epoch: u64,
    samples: Result<ModelFrame, String>,
}

struct HelperLaunch {
    python: PathBuf,
    models: PathBuf,
    reference: PathBuf,
    cancelled: Arc<AtomicBool>,
}

/// A prefilled playout queue gives the helper time to finish each 40-ms inference batch.
pub(crate) struct VoxLockStage {
    tx: Option<SyncSender<Request>>,
    rx: Receiver<Response>,
    worker: Option<thread::JoinHandle<()>>,
    child: Arc<Mutex<Option<Child>>>,
    converter: Converter,
    epoch: u64,
    queued_epochs: VecDeque<u64>,
    playout: VecDeque<ModelFrame>,
}

impl VoxLockStage {
    pub(crate) fn start() -> Result<Self, String> {
        let python = absolute_env("OPENKRISP_VOXLOCK_PYTHON")?;
        let models = absolute_env("OPENKRISP_VOXLOCK_MODELS")?;
        let reference = absolute_env("OPENKRISP_VOXLOCK_REFERENCE")?;
        Self::start_from_paths(python, models, reference, None)
    }

    /// Start a one-shot preview stage, abandoning startup promptly when its owner goes away.
    pub(crate) fn start_cancellable(cancelled: &AtomicBool) -> Result<Self, String> {
        let python = absolute_env("OPENKRISP_VOXLOCK_PYTHON")?;
        let models = absolute_env("OPENKRISP_VOXLOCK_MODELS")?;
        let reference = absolute_env("OPENKRISP_VOXLOCK_REFERENCE")?;
        Self::start_from_paths(python, models, reference, Some(cancelled))
    }

    fn start_from_paths(
        python: PathBuf,
        models: PathBuf,
        reference: PathBuf,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Self, String> {
        if is_cancelled(cancelled) {
            return Err("VoxLock startup cancelled".into());
        }
        ensure_models(&models)?;
        let snapshot = private_snapshot_dir()
            .map_err(|e| format!("cannot create private VoxLock snapshot: {e}"))?;
        let private_reference = snapshot.path().join("reference.wav");
        snapshot_reference(&reference, &private_reference)?;
        let (tx, input) = mpsc::sync_channel(INPUT_QUEUE_FRAMES);
        let (output, rx) = mpsc::sync_channel(OUTPUT_QUEUE_FRAMES);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let child = Arc::new(Mutex::new(None));
        let worker_cancelled = Arc::new(AtomicBool::new(false));
        let worker_child = Arc::clone(&child);
        let helper_launch = HelperLaunch {
            python,
            models,
            reference: private_reference.clone(),
            cancelled: Arc::clone(&worker_cancelled),
        };
        let worker = thread::Builder::new()
            .name("voxlock-transport".into())
            .spawn(move || {
                let _snapshot = snapshot;
                let _ = helper_loop(helper_launch, input, output, ready_tx, worker_child);
            })
            .map_err(|e| format!("cannot start VoxLock helper thread: {e}"))?;
        let startup = wait_for_ready(&ready_rx, cancelled, &worker_cancelled);
        if !matches!(&startup, Ok(Ok(()))) {
            // This closes the spawn/register race before cleanup observes the child holder.
            worker_cancelled.store(true, Ordering::Release);
        }
        match startup {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                cleanup_startup(tx, child, worker);
                return Err(e);
            }
            Err(error) => {
                cleanup_startup(tx, child, worker);
                return Err(error);
            }
        }
        // READY follows model construction, which opens and consumes this file. It is no longer
        // needed by the child, so remove sensitive enrollment audio before live processing.
        if fs::remove_file(&private_reference).is_err() {
            cleanup_startup(tx, child, worker);
            return Err("cannot remove private VoxLock reference snapshot".into());
        }
        let mut stage = Self {
            tx: Some(tx),
            rx,
            worker: Some(worker),
            child,
            converter: Converter::new(),
            epoch: 0,
            queued_epochs: VecDeque::with_capacity(OUTPUT_QUEUE_FRAMES),
            playout: VecDeque::with_capacity(TRANSPORT_PREROLL_FRAMES),
        };
        for _ in 0..TRANSPORT_PREROLL_FRAMES {
            if is_cancelled(cancelled) {
                return Err("VoxLock startup cancelled".into());
            }
            stage.enqueue([0.0; MODEL_SAMPLES])?;
        }
        // Do the first three batch exchanges at startup. This preserves twelve complete output
        // frames (120 ms) of slack, so batch jitter cannot block the first paced callbacks.
        for _ in 0..TRANSPORT_PREROLL_FRAMES {
            let output = stage.receive_with_cancel(FRAME_TIMEOUT, cancelled)?;
            stage.playout.push_back(output);
        }
        Ok(stage)
    }

    #[cfg(test)]
    pub(crate) fn process(&mut self, frame: &mut [f32]) -> Result<(), String> {
        self.process_with_budget(frame, FRAME_TIMEOUT)
    }

    /// Process one 10-ms frame without waiting longer than the caller's remaining live budget.
    /// The supplied budget is capped by the finite helper liveness watchdog. Callers serving a
    /// device cadence should pass output-ring slack rather than the offline watchdog horizon.
    pub(crate) fn process_with_budget(
        &mut self,
        frame: &mut [f32],
        remaining: Duration,
    ) -> Result<(), String> {
        if frame.len() != INPUT_SAMPLES {
            return Err(format!(
                "VoxLock requires {INPUT_SAMPLES} mono samples, got {}",
                frame.len()
            ));
        }
        if frame.iter().any(|sample| !sample.is_finite()) {
            return Err("VoxLock rejects non-finite PCM".into());
        }
        let input: &[f32; INPUT_SAMPLES] = (&*frame)
            .try_into()
            .map_err(|_| "VoxLock frame conversion failed")?;
        let downsampled = self.converter.down(input);
        self.enqueue(downsampled)?;
        let filtered = match self.playout.pop_front() {
            Some(output) => output,
            None => self.receive_with_budget(remaining.min(FRAME_TIMEOUT))?,
        };
        self.converter.up(
            &filtered,
            frame
                .try_into()
                .map_err(|_| "VoxLock frame conversion failed")?,
        );
        Ok(())
    }

    pub(crate) fn reset(&mut self) -> Result<(), String> {
        self.epoch = self.epoch.wrapping_add(1);
        self.queued_epochs.clear();
        self.drain_responses();
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        self.send(Request::Reset { done: done_tx })?;
        match done_rx.recv_timeout(RESET_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return self.fail(e),
            Err(_) => return self.fail("VoxLock helper reset deadline exceeded".into()),
        }
        self.drain_responses();
        self.converter.reset();
        self.playout.clear();
        for _ in 0..TRANSPORT_PREROLL_FRAMES {
            self.enqueue([0.0; MODEL_SAMPLES])?;
        }
        for _ in 0..TRANSPORT_PREROLL_FRAMES {
            let output = self.receive()?;
            self.playout.push_back(output);
        }
        Ok(())
    }

    /// 30-ms native output FIFO + 120-ms transport preroll + resampler group delay.
    pub(crate) fn latency(&self) -> Duration {
        Duration::from_secs_f64(self.latency_frames_48k() as f64 / 48_000.0)
    }

    pub(crate) fn latency_frames_48k(&self) -> usize {
        LATENCY_FRAMES_48K
    }
    fn enqueue(&mut self, samples: ModelFrame) -> Result<(), String> {
        self.send(Request::Frame {
            epoch: self.epoch,
            samples,
        })?;
        self.queued_epochs.push_back(self.epoch);
        Ok(())
    }
    fn send(&self, request: Request) -> Result<(), String> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| "VoxLock helper is unavailable".to_owned())?;
        match tx.try_send(request) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                self.fail("VoxLock transport input backlog exceeded".into())
            }
            Err(TrySendError::Disconnected(_)) => self.fail("VoxLock helper is unavailable".into()),
        }
    }
    fn receive(&mut self) -> Result<ModelFrame, String> {
        self.receive_with_budget(FRAME_TIMEOUT)
    }
    fn receive_with_cancel(
        &mut self,
        budget: Duration,
        cancelled: Option<&AtomicBool>,
    ) -> Result<ModelFrame, String> {
        let expected = self
            .queued_epochs
            .pop_front()
            .ok_or_else(|| "VoxLock transport response order failed".to_owned())?;
        let started = std::time::Instant::now();
        loop {
            if is_cancelled(cancelled) {
                return self.fail("VoxLock startup cancelled".into());
            }
            let remaining = budget.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return self.fail("VoxLock helper frame deadline exceeded".into());
            }
            match self.rx.recv_timeout(remaining.min(START_POLL_INTERVAL)) {
                Ok(Response { epoch, samples }) if epoch == expected => {
                    return samples
                        .and_then(|frame| {
                            if frame.iter().all(|s| s.is_finite()) {
                                Ok(frame)
                            } else {
                                Err("VoxLock helper returned non-finite PCM".into())
                            }
                        })
                        .or_else(|e| self.fail(e));
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return self.fail("VoxLock helper transport closed unexpectedly".into());
                }
            }
        }
    }
    fn receive_with_budget(&mut self, budget: Duration) -> Result<ModelFrame, String> {
        let expected = self
            .queued_epochs
            .pop_front()
            .ok_or_else(|| "VoxLock transport response order failed".to_owned())?;
        let started = std::time::Instant::now();
        loop {
            match self
                .rx
                .recv_timeout(budget.saturating_sub(started.elapsed()))
            {
                Ok(Response { epoch, samples }) if epoch == expected => {
                    return samples
                        .and_then(|frame| {
                            if frame.iter().all(|s| s.is_finite()) {
                                Ok(frame)
                            } else {
                                Err("VoxLock helper returned non-finite PCM".into())
                            }
                        })
                        .or_else(|e| self.fail(e));
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => {
                    return self.fail("VoxLock helper frame deadline exceeded".into());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return self.fail("VoxLock helper transport closed unexpectedly".into());
                }
            }
        }
    }
    fn drain_responses(&mut self) {
        while !matches!(
            self.rx.try_recv(),
            Err(TryRecvError::Empty | TryRecvError::Disconnected)
        ) {}
    }
    fn fail<T>(&self, error: String) -> Result<T, String> {
        kill_and_reap(&self.child);
        Err(error)
    }
}
impl Drop for VoxLockStage {
    fn drop(&mut self) {
        kill_and_reap(&self.child);
        // A ready helper can be waiting indefinitely for requests. Disconnect it before joining.
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn is_cancelled(cancelled: Option<&AtomicBool>) -> bool {
    cancelled.is_some_and(|signal| signal.load(Ordering::Acquire))
}

fn wait_for_ready(
    ready: &Receiver<Result<(), String>>,
    cancelled: Option<&AtomicBool>,
    worker_cancelled: &AtomicBool,
) -> Result<Result<(), String>, String> {
    let started = std::time::Instant::now();
    loop {
        if is_cancelled(cancelled) {
            worker_cancelled.store(true, Ordering::Release);
            return Err("VoxLock startup cancelled".into());
        }
        let remaining = START_TIMEOUT.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            worker_cancelled.store(true, Ordering::Release);
            return Err("VoxLock helper startup timed out".into());
        }
        match ready.recv_timeout(remaining.min(START_POLL_INTERVAL)) {
            Ok(startup) => return Ok(startup),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                worker_cancelled.store(true, Ordering::Release);
                return Err("VoxLock helper startup receiver closed".into());
            }
        }
    }
}

fn cleanup_startup(
    tx: SyncSender<Request>,
    child: Arc<Mutex<Option<Child>>>,
    worker: thread::JoinHandle<()>,
) {
    kill_and_reap(&child);
    drop(tx);
    let _ = worker.join();
}
fn absolute_env(name: &str) -> Result<PathBuf, String> {
    let path =
        PathBuf::from(env::var_os(name).ok_or_else(|| format!("{name} must be explicitly set"))?);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!("{name} must be an absolute path"))
    }
}
fn ensure_models(models: &Path) -> Result<(), String> {
    for file in [
        "chunk_int8.onnx",
        "enroll.onnx",
        "wespeaker_en_voxceleb_resnet34_LM.onnx",
    ] {
        if !models.join(file).is_file() {
            return Err(format!("VoxLock required model file {file} is absent"));
        }
    }
    Ok(())
}

fn private_snapshot_dir() -> std::io::Result<tempfile::TempDir> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let mut builder = tempfile::Builder::new();
    builder.prefix("openkrisp-voxlock-");
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder.tempdir()
}

/// Copy exactly a bounded regular file after opening it. Opening with O_NONBLOCK prevents a
/// replacement FIFO from making startup hang between pathname validation and the copy.
fn snapshot_reference(source: &Path, destination: &Path) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut input = options
        .open(source)
        .map_err(|_| "VoxLock reference is not a readable regular file")?;
    let metadata = input
        .metadata()
        .map_err(|_| "VoxLock reference is not a readable regular file")?;
    if !metadata.is_file() || metadata.len() > MAX_REFERENCE_BYTES {
        return Err("VoxLock reference is not a readable regular file".into());
    }
    let mut output_options = OpenOptions::new();
    output_options.write(true).create_new(true);
    #[cfg(unix)]
    output_options.mode(0o600);
    let mut output = output_options
        .open(destination)
        .map_err(|_| "cannot create private VoxLock snapshot")?;
    let copied = std::io::copy(
        &mut Read::by_ref(&mut input).take(MAX_REFERENCE_BYTES + 1),
        &mut output,
    )
    .map_err(|_| "cannot snapshot VoxLock reference")?;
    if copied > MAX_REFERENCE_BYTES {
        return Err("VoxLock reference exceeds snapshot limit".into());
    }
    Ok(())
}

fn helper_loop(
    launch: HelperLaunch,
    rx: Receiver<Request>,
    tx: SyncSender<Response>,
    ready: SyncSender<Result<(), String>>,
    holder: Arc<Mutex<Option<Child>>>,
) -> Result<(), String> {
    if launch.cancelled.load(Ordering::Acquire) {
        return Err("VoxLock startup cancelled".into());
    }
    let mut child = match Command::new(&launch.python)
        .arg("-I")
        .arg("-B")
        .arg("-c")
        .arg(include_str!("voxlock_helper.py"))
        .env("OPENKRISP_VOXLOCK_MODELS", &launch.models)
        .env("OPENKRISP_VOXLOCK_REFERENCE", &launch.reference)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            let error = format!("cannot spawn VoxLock helper: {error}");
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };
    let mut input = child
        .stdin
        .take()
        .ok_or("VoxLock helper stdin unavailable")?;
    let mut output = child
        .stdout
        .take()
        .ok_or("VoxLock helper stdout unavailable")?;
    *holder
        .lock()
        .map_err(|_| "VoxLock process mutex poisoned")? = Some(child);
    // Startup cancellation can race process registration. The starter may have observed an
    // empty holder before this assignment, so the worker also owns this post-registration reap.
    if launch.cancelled.load(Ordering::Acquire) {
        kill_and_reap(&holder);
        return Err("VoxLock startup cancelled".into());
    }
    let mut marker = [0; 5];
    let startup = output
        .read_exact(&mut marker)
        .map_err(|_| "VoxLock helper did not confirm enrollment".to_owned())
        .and_then(|_| {
            if marker == *b"READY" {
                Ok(())
            } else {
                Err("VoxLock helper did not confirm enrollment".into())
            }
        });
    let _ = ready.send(startup.clone());
    if let Err(error) = startup {
        kill_and_reap(&holder);
        return Err(error);
    }
    let mut pending = VecDeque::with_capacity(HELPER_BATCH_FRAMES);
    for request in rx {
        match request {
            Request::Frame { epoch, samples } => {
                if let Err(e) = write_frame(&mut input, &samples) {
                    let _ = tx.try_send(Response {
                        epoch,
                        samples: Err(e),
                    });
                    break;
                }
                pending.push_back(epoch);
                if pending.len() == HELPER_BATCH_FRAMES {
                    if let Err(e) = input
                        .flush()
                        .map_err(|_| "VoxLock protocol write failed".to_owned())
                    {
                        for epoch in pending.drain(..) {
                            let _ = tx.try_send(Response {
                                epoch,
                                samples: Err(e.clone()),
                            });
                        }
                        break;
                    }
                    if let Err(e) = read_batch(&mut output, &mut pending, &tx) {
                        let _ = tx.try_send(Response {
                            epoch: pending.pop_front().unwrap_or(0),
                            samples: Err(e),
                        });
                        break;
                    }
                }
            }
            Request::Reset { done } => {
                // The helper's wire reader is deliberately batch based: a reset cannot be placed
                // in the middle of a 640-sample payload. Complete an otherwise partial batch with
                // zeros, return (and let the caller discard) every pre-reset response, then reset.
                let result = flush_partial_batch(&mut input, &mut output, &mut pending, &tx)
                    .and_then(|_| write_reset(&mut input, &mut output));
                if result.is_err() {
                    kill_and_reap(&holder);
                }
                let failed = result.is_err();
                let _ = done.send(result);
                if failed {
                    break;
                }
            }
        }
    }
    kill_and_reap(&holder);
    Ok(())
}
fn write_frame(input: &mut ChildStdin, frame: &ModelFrame) -> Result<(), String> {
    // Keep each wire record contiguous and below PIPE_BUF. `exact()` on the Python side can
    // tolerate split writes, but a single record write makes framing independent of stdio
    // buffering at batch boundaries.
    let mut bytes = [0; MODEL_SAMPLES * 4 + 1];
    bytes[0] = b'P';
    for (i, sample) in frame.iter().enumerate() {
        bytes[1 + i * 4..1 + i * 4 + 4].copy_from_slice(&sample.to_le_bytes());
    }
    input
        .write_all(&bytes)
        .map_err(|_| "VoxLock protocol write failed".into())
}
fn flush_partial_batch(
    input: &mut ChildStdin,
    output: &mut ChildStdout,
    pending: &mut VecDeque<u64>,
    tx: &SyncSender<Response>,
) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    while pending.len() < HELPER_BATCH_FRAMES {
        write_frame(input, &[0.0; MODEL_SAMPLES])?;
        pending.push_back(u64::MAX);
    }
    input.flush().map_err(|_| "VoxLock protocol write failed")?;
    read_batch(output, pending, tx)
}
fn read_batch(
    output: &mut ChildStdout,
    pending: &mut VecDeque<u64>,
    tx: &SyncSender<Response>,
) -> Result<(), String> {
    for _ in 0..HELPER_BATCH_FRAMES {
        let epoch = pending
            .pop_front()
            .ok_or("VoxLock transport batch order failed")?;
        tx.try_send(Response {
            epoch,
            samples: read_frame(output),
        })
        .map_err(|_| "VoxLock response backlog exceeded")?;
    }
    Ok(())
}
fn read_frame(output: &mut ChildStdout) -> Result<ModelFrame, String> {
    let mut marker = [0];
    output
        .read_exact(&mut marker)
        .map_err(|_| "VoxLock protocol read failed")?;
    if marker[0] != b'O' {
        return Err("VoxLock protocol response mismatch".into());
    }
    let mut bytes = [0; MODEL_SAMPLES * 4];
    output
        .read_exact(&mut bytes)
        .map_err(|_| "VoxLock protocol read failed")?;
    let mut frame = [0.0; MODEL_SAMPLES];
    for (i, sample) in frame.iter_mut().enumerate() {
        *sample = f32::from_le_bytes(
            bytes[i * 4..i * 4 + 4]
                .try_into()
                .map_err(|_| "VoxLock protocol decode failed")?,
        );
    }
    Ok(frame)
}
fn write_reset(input: &mut ChildStdin, output: &mut ChildStdout) -> Result<(), String> {
    input
        .write_all(b"R")
        .and_then(|_| input.flush())
        .map_err(|_| "VoxLock protocol write failed")?;
    let mut marker = [0];
    output
        .read_exact(&mut marker)
        .map_err(|_| "VoxLock protocol read failed")?;
    if marker[0] == b'R' {
        Ok(())
    } else {
        Err("VoxLock protocol response mismatch".into())
    }
}
fn kill_and_reap(holder: &Arc<Mutex<Option<Child>>>) {
    if let Ok(mut guard) = holder.lock()
        && let Some(mut child) = guard.take()
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{BufReader, BufWriter},
        thread,
        time::{Duration, Instant},
    };
    #[test]
    fn invalid_handshake_reaps_child() {
        let (request_tx, request_rx) = mpsc::sync_channel(1);
        let (response_tx, _response_rx) = mpsc::sync_channel(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let child = Arc::new(Mutex::new(None));
        let result = helper_loop(
            HelperLaunch {
                python: PathBuf::from("/bin/sh"),
                models: PathBuf::from("/models"),
                reference: PathBuf::from("/reference"),
                cancelled: Arc::new(AtomicBool::new(false)),
            },
            request_rx,
            response_tx,
            ready_tx,
            Arc::clone(&child),
        );
        drop(request_tx);
        assert!(result.is_err());
        assert!(ready_rx.recv().expect("ready").is_err());
        assert!(child.lock().expect("child lock").is_none());
    }
    #[test]
    fn missing_wespeaker_model_is_rejected_before_helper_start() {
        let models = tempfile::tempdir().expect("models directory");
        fs::write(models.path().join("chunk_int8.onnx"), []).expect("chunk model");
        fs::write(models.path().join("enroll.onnx"), []).expect("enroll model");
        assert_eq!(
            ensure_models(models.path()).expect_err("missing WeSpeaker model must fail"),
            "VoxLock required model file wespeaker_en_voxceleb_resnet34_LM.onnx is absent"
        );
    }
    #[test]
    fn hung_child_is_killed_and_reaped() {
        let child = Arc::new(Mutex::new(Some(
            Command::new("/bin/sh")
                .args(["-c", "exec sleep 60"])
                .spawn()
                .expect("spawn sleeper"),
        )));
        let started = Instant::now();
        kill_and_reap(&child);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(child.lock().expect("child lock").is_none());
    }
    #[test]
    fn stalled_response_fails_closed_without_writing_raw_output() {
        let (input_tx, _input_rx) = mpsc::sync_channel(1);
        let (_output_tx, output_rx) = mpsc::sync_channel(1);
        let child = Arc::new(Mutex::new(Some(
            Command::new("/bin/sh")
                .args(["-c", "exec sleep 60"])
                .spawn()
                .expect("spawn stalled helper"),
        )));
        let mut stage = VoxLockStage {
            tx: Some(input_tx),
            rx: output_rx,
            worker: None,
            child: Arc::clone(&child),
            converter: Converter::new(),
            epoch: 0,
            queued_epochs: VecDeque::new(),
            playout: VecDeque::new(),
        };
        let original = [0.25_f32; INPUT_SAMPLES];
        let mut raw_output = original;
        let started = Instant::now();
        assert!(stage.process(&mut raw_output).is_err());
        let elapsed = started.elapsed();
        assert!(elapsed >= FRAME_TIMEOUT, "response deadline did not apply");
        assert!(
            elapsed < Duration::from_secs(2),
            "stalled response was not bounded"
        );
        assert_eq!(raw_output, original, "failed stage wrote raw output");
        assert!(stage.playout.is_empty(), "failed stage buffered output");
        assert!(child.lock().expect("child lock").is_none());
    }
    #[test]
    fn stalled_response_obeys_live_budget_without_writing_raw_output() {
        let (input_tx, _input_rx) = mpsc::sync_channel(1);
        let (_output_tx, output_rx) = mpsc::sync_channel(1);
        let child = Arc::new(Mutex::new(Some(
            Command::new("/bin/sh")
                .args(["-c", "exec sleep 60"])
                .spawn()
                .expect("spawn stalled helper"),
        )));
        let mut stage = VoxLockStage {
            tx: Some(input_tx),
            rx: output_rx,
            worker: None,
            child: Arc::clone(&child),
            converter: Converter::new(),
            epoch: 0,
            queued_epochs: VecDeque::new(),
            playout: VecDeque::new(),
        };
        let original = [0.25_f32; INPUT_SAMPLES];
        let mut raw_output = original;
        let budget = Duration::from_millis(10);
        let started = Instant::now();
        assert!(stage.process_with_budget(&mut raw_output, budget).is_err());
        assert!(started.elapsed() >= budget, "live budget did not apply");
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "live wait exceeded budget"
        );
        assert_eq!(raw_output, original, "failed stage wrote raw output");
        assert!(stage.playout.is_empty(), "failed stage buffered output");
        assert!(child.lock().expect("child lock").is_none());
    }
    #[cfg(unix)]
    #[test]
    fn reference_snapshot_permissions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let directory = private_snapshot_dir().expect("private directory");
        assert_eq!(
            directory
                .path()
                .metadata()
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let source = directory.path().join("source.wav");
        let destination = directory.path().join("reference.wav");
        fs::write(&source, [0_u8; 32]).expect("source file");
        snapshot_reference(&source, &destination).expect("snapshot");
        assert_eq!(
            destination
                .metadata()
                .expect("snapshot metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    #[test]
    fn nonfinite_response_is_rejected() {
        let (input_tx, _input_rx) = mpsc::sync_channel(1);
        let (output_tx, output_rx) = mpsc::sync_channel(1);
        let child = Arc::new(Mutex::new(None));
        let mut stage = VoxLockStage {
            tx: Some(input_tx),
            rx: output_rx,
            worker: None,
            child,
            converter: Converter::new(),
            epoch: 7,
            queued_epochs: VecDeque::from([7]),
            playout: VecDeque::new(),
        };
        output_tx
            .send(Response {
                epoch: 7,
                samples: Ok([f32::NAN; MODEL_SAMPLES]),
            })
            .expect("send");
        assert!(stage.receive().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cancellable_start_reaps_a_ready_but_idle_local_helper() {
        use std::{
            os::unix::fs::PermissionsExt,
            sync::atomic::{AtomicBool, Ordering},
        };

        let directory = tempfile::tempdir().expect("test directory");
        let models = directory.path().join("models");
        fs::create_dir(&models).expect("models directory");
        for model in [
            "chunk_int8.onnx",
            "enroll.onnx",
            "wespeaker_en_voxceleb_resnet34_LM.onnx",
        ] {
            fs::write(models.join(model), []).expect("model file");
        }
        let reference = directory.path().join("reference.wav");
        fs::write(&reference, [0_u8; 16]).expect("reference");
        let pid_file = directory.path().join("helper.pid");
        let helper = directory.path().join("ready-then-idle.sh");
        fs::write(
            &helper,
            format!(
                "#!/bin/sh\necho $$ > {:?}\nprintf READY\nexec sleep 60\n",
                pid_file
            ),
        )
        .expect("helper script");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).expect("helper mode");

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::clone(&cancelled);
        let pid_for_thread = pid_file.clone();
        let setter = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !pid_for_thread.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            assert!(pid_for_thread.exists(), "fake helper was not started");
            cancellation.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let error = match VoxLockStage::start_from_paths(
            helper,
            models,
            reference,
            Some(cancelled.as_ref()),
        ) {
            Ok(_) => panic!("cancelled startup must fail"),
            Err(error) => error,
        };
        setter.join().expect("cancellation setter");
        assert_eq!(error, "VoxLock startup cancelled");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "cancellation was not bounded"
        );

        let pid = fs::read_to_string(pid_file)
            .expect("helper pid")
            .trim()
            .parse::<libc::pid_t>()
            .expect("numeric helper pid");
        // The local shell's process lookup must fail after cleanup reaps the fake helper.
        assert!(
            !Command::new("/bin/sh")
                .args(["-c", "kill -0 \"$1\"", "sh", &pid.to_string()])
                .status()
                .expect("inspect fake helper")
                .success(),
            "helper process leaked"
        );
    }

    #[test]
    fn latency_frame_count_is_exact() {
        let (input_tx, _input_rx) = mpsc::sync_channel(1);
        let (_output_tx, output_rx) = mpsc::sync_channel(1);
        let stage = VoxLockStage {
            tx: Some(input_tx),
            rx: output_rx,
            worker: None,
            child: Arc::new(Mutex::new(None)),
            converter: Converter::new(),
            epoch: 0,
            queued_epochs: VecDeque::new(),
            playout: VecDeque::new(),
        };
        assert_eq!(stage.latency_frames_48k(), 7296);
        assert_eq!(stage.latency(), Duration::from_millis(152));
    }

    /// File-backed stage driver. Input/output are exact raw f32le mono 48-kHz frames.
    /// Set `OPENKRISP_VOXLOCK_BENCH_PACED=1` to additionally check device-paced behavior.
    #[test]
    #[ignore = "requires explicit VoxLock model/reference configuration and benchmark files"]
    fn benchmark_voxlock_stream() {
        let input_path = env::var_os("OPENKRISP_VOXLOCK_BENCH_INPUT").expect("benchmark input");
        let output_path = env::var_os("OPENKRISP_VOXLOCK_BENCH_OUTPUT").expect("benchmark output");
        let mut input = BufReader::new(File::open(input_path).expect("open benchmark input"));
        let mut output =
            BufWriter::new(File::create(output_path).expect("create benchmark output"));
        let mut stage = VoxLockStage::start().expect("start VoxLock");
        let paced = env::var("OPENKRISP_VOXLOCK_BENCH_PACED").is_ok_and(|value| value == "1");
        let started = Instant::now();
        let mut next_device_callback = started;
        let mut process_us = Vec::new();
        let mut lateness_us = Vec::new();
        loop {
            let mut bytes = [0_u8; INPUT_SAMPLES * 4];
            match input.read_exact(&mut bytes) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(error) => panic!("read benchmark input: {error}"),
            }
            let mut frame = [0.0; INPUT_SAMPLES];
            for (index, sample) in frame.iter_mut().enumerate() {
                *sample =
                    f32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().expect("index"));
            }
            if paced {
                thread::sleep(next_device_callback.saturating_duration_since(Instant::now()));
                lateness_us.push(
                    Instant::now()
                        .saturating_duration_since(next_device_callback)
                        .as_micros() as u64,
                );
                next_device_callback += Duration::from_millis(10);
            }
            let process_started = Instant::now();
            stage.process(&mut frame).expect("process benchmark frame");
            process_us.push(process_started.elapsed().as_micros() as u64);
            for sample in frame {
                output
                    .write_all(&sample.to_le_bytes())
                    .expect("write benchmark output");
            }
        }
        output.flush().expect("flush benchmark output");
        let elapsed_seconds = started.elapsed().as_secs_f64();
        process_us.sort_unstable();
        lateness_us.sort_unstable();
        let percentile = |values: &[u64], numerator: usize| {
            values
                .get(values.len().saturating_sub(1) * numerator / 100)
                .copied()
                .unwrap_or_default()
        };
        let p95_process_us = percentile(&process_us, 95);
        let max_process_us = process_us.last().copied().unwrap_or_default();
        let p95_lateness_us = percentile(&lateness_us, 95);
        let max_lateness_us = lateness_us.last().copied().unwrap_or_default();
        let latency_frames = (stage.latency().as_secs_f64() * 48_000.0).round() as usize;
        println!(
            "VOXLOCK_BENCHMARK_STAGE={{\"latency_frames\":{latency_frames},\"elapsed_seconds\":{elapsed_seconds},\"paced\":{paced},\"p95_process_us\":{p95_process_us},\"max_process_us\":{max_process_us},\"p95_lateness_us\":{p95_lateness_us},\"max_lateness_us\":{max_lateness_us}}}"
        );
        if paced {
            assert!(
                p95_process_us < 10_000,
                "p95 process call exceeded device cadence"
            );
            assert!(
                max_lateness_us <= 20_000,
                "device pacing fell behind by over two blocks"
            );
        }
    }
}
