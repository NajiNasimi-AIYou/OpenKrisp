//! Native-only meeting recorder.  PCM never crosses the Tauri IPC boundary.

#[cfg(any(target_os = "linux", test))]
mod playback;
mod storage;

#[cfg(test)]
mod end_to_end;
#[cfg(test)]
mod playback_tests;

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use audio_engine::{MeetingTimeline, RecordingLease, RecordingSources};
use serde::Serialize;

pub(crate) use storage::MeetingSummary;
use storage::{MeetingWriter, Store};

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum PlaybackSource {
    #[cfg(not(target_os = "linux"))]
    File { path: String },
    #[cfg(target_os = "linux")]
    Loopback { url: String },
}

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_BLOCKS_PER_SOURCE_TICK: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Idle,
    Recording,
    Finalizing,
    Error,
}

impl Phase {
    const fn wire(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Finalizing => "finalizing",
            Self::Error => "error",
        }
    }
}

/// Exact renderer wire schema. Keep this independent from native session objects.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingStatus {
    phase: &'static str,
    you_available: bool,
    remote_available: bool,
    you: bool,
    remote: bool,
    elapsed_ms: u64,
    gap_count: u64,
    error: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct StartRequest {
    pub you: bool,
    pub remote: bool,
}

struct SharedSession {
    phase: Phase,
    selected: [bool; 2],
    start_ns: u64,
    gap_count: u64,
    error: Option<String>,
    stop: Option<StopSignal>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Default for SharedSession {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            selected: [false; 2],
            start_ns: 0,
            gap_count: 0,
            error: None,
            stop: None,
            worker: None,
        }
    }
}

#[derive(Clone)]
struct StopSignal {
    cutoff_ns: Arc<AtomicU64>,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            cutoff_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    fn request(&self, now_ns: u64) {
        // The first request establishes the exact Stop cutoff; later Stop IPCs are idempotent.
        let _ =
            self.cutoff_ns
                .compare_exchange(0, now_ns.max(1), Ordering::AcqRel, Ordering::Acquire);
    }
}

/// Service-owned state. The only mutex protects inexpensive status transitions. The worker owns
/// the lease, timeline and WAV writer, so native UI/event-loop threads never wait on disk I/O.
#[derive(Clone)]
pub(crate) struct MeetingService {
    store: Store,
    sources: RecordingSources,
    session: Arc<Mutex<SharedSession>>,
    lifecycle: Arc<Mutex<()>>,
    shutting_down: Arc<AtomicBool>,
    update_blocked: Arc<AtomicBool>,
    window_closed: Arc<AtomicBool>,
    #[cfg(any(target_os = "linux", test))]
    playback: Arc<Mutex<Option<(String, playback::PlaybackServer)>>>,
}

impl MeetingService {
    pub(crate) fn new(root: PathBuf, sources: RecordingSources) -> io::Result<Self> {
        let store = Store::new(root);
        // The recording library is optional application data. A corrupt historical entry must
        // not prevent the audio engine/UI from starting; individual list/start calls surface
        // their own precise storage failures and recovery is retried on the next launch.
        let _ = store.recover();
        Ok(Self {
            store,
            sources,
            session: Arc::new(Mutex::new(SharedSession::default())),
            lifecycle: Arc::new(Mutex::new(())),
            shutting_down: Arc::new(AtomicBool::new(false)),
            update_blocked: Arc::new(AtomicBool::new(false)),
            window_closed: Arc::new(AtomicBool::new(false)),
            #[cfg(any(target_os = "linux", test))]
            playback: Arc::new(Mutex::new(None)),
        })
    }

    pub(crate) fn status(&self) -> MeetingStatus {
        let available = self.sources.available();
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        MeetingStatus {
            phase: session.phase.wire(),
            you_available: available[0],
            remote_available: available[1],
            you: session.selected[0],
            remote: session.selected[1],
            elapsed_ms: elapsed_ms(session.start_ns, self.sources.now_ns(), session.phase),
            gap_count: session.gap_count,
            error: session.error.clone(),
        }
    }

    pub(crate) fn start(&self, request: StartRequest) -> Result<MeetingStatus, String> {
        if self.shutting_down.load(Ordering::Acquire)
            || self.update_blocked.load(Ordering::Acquire)
            || self.window_closed.load(Ordering::Acquire)
        {
            return Err("OpenKrisp is updating or shutting down.".to_owned());
        }
        // Start and shutdown serialize their setup/teardown, but Stop deliberately does not
        // acquire this mutex: a close request must publish its cutoff even while disk setup is
        // underway.
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.shutting_down.load(Ordering::Acquire)
            || self.update_blocked.load(Ordering::Acquire)
            || self.window_closed.load(Ordering::Acquire)
        {
            return Err("OpenKrisp is updating or shutting down.".to_owned());
        }
        let selected = [request.you, request.remote];
        if !selected.into_iter().any(|enabled| enabled) {
            return Err("Select at least one ready audio source.".to_owned());
        }
        let available = self.sources.available();
        if selected
            .into_iter()
            .zip(available)
            .any(|(chosen, ready)| chosen && !ready)
        {
            return Err("A selected audio source is no longer ready.".to_owned());
        }
        let signal = StopSignal::new();

        // Claim the state before arming input. This serializes concurrent Start IPCs without
        // retaining the mutex during Store I/O or the worker's lifetime.
        {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.window_closed.load(Ordering::Acquire) {
                return Err("OpenKrisp window is closed.".to_owned());
            }
            if session.phase != Phase::Idle && session.phase != Phase::Error {
                return Err("A meeting recording is already active.".to_owned());
            }
            *session = SharedSession {
                phase: Phase::Finalizing,
                selected,
                stop: Some(signal.clone()),
                ..SharedSession::default()
            };
        }

        let lease = match self.sources.begin(selected) {
            Ok(lease) => lease,
            Err(error) => {
                self.fail(error.clone());
                return Err(error);
            }
        };
        // Do not reserve an on-disk session until the route fan-out has armed successfully.
        // A lease contains only bounded post-start PCM and is dropped on storage failure.
        let writer = match self.store.begin(selected) {
            Ok(writer) => writer,
            Err(error) => {
                drop(lease);
                self.fail(error.to_string());
                return Err("Could not create the local recording.".to_owned());
            }
        };
        let start_ns = lease.start_ns();
        {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // A close/Stop can arrive while source/store setup runs. Preserve that already
            // published cutoff instead of reviving a hidden recorder.
            session.phase = if signal.cutoff_ns.load(Ordering::Acquire) == 0 {
                Phase::Recording
            } else {
                Phase::Finalizing
            };
            session.start_ns = start_ns;
            session.stop = Some(signal.clone());
            session.error = None;
        }
        let worker = match spawn_worker(
            self.sources.clone(),
            self.session.clone(),
            signal,
            lease,
            writer,
            selected,
            start_ns,
        ) {
            Ok(worker) => worker,
            Err(error) => {
                self.fail(error.to_string());
                return Err("Could not start the recording worker.".to_owned());
            }
        };
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .worker = Some(worker);
        Ok(self.status())
    }

    /// Nonblocking and idempotent. A worker publishes Idle only after `finish` has committed.
    pub(crate) fn stop(&self) -> MeetingStatus {
        let signal = {
            let mut session = self
                .session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if session.phase == Phase::Recording {
                session.phase = Phase::Finalizing;
            }
            session.stop.clone()
        };
        if let Some(signal) = signal {
            signal.request(self.sources.now_ns());
        }
        self.status()
    }

    /// Called from the existing blocking shutdown task. Finalizing before engine teardown keeps
    /// the last armed blocks available and ensures a native quit never abandons an open WAV.
    pub(crate) fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.stop();
        let worker = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .worker
            .take();
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        self.revoke_playback();
    }

    /// Atomically prevents a new recorder from being armed while update installation is pending.
    pub(crate) fn block_for_update(&self) -> Result<(), String> {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(session.phase, Phase::Recording | Phase::Finalizing) {
            return Err("Stop meeting recording before installing the update.".to_owned());
        }
        self.update_blocked.store(true, Ordering::Release);
        Ok(())
    }

    pub(crate) fn unblock_after_update(&self) {
        self.update_blocked.store(false, Ordering::Release);
    }

    pub(crate) fn list(&self) -> io::Result<Vec<MeetingSummary>> {
        self.store.list()
    }

    pub(crate) fn delete(&self, id: &str) -> io::Result<()> {
        // Serialize deletion with lookup/open/publication. A successful delete cannot race a
        // newly published ticket for the same session, while deleting another item preserves
        // the active item.
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.store.delete(id)?;
        self.revoke_playback_id(id);
        Ok(())
    }

    pub(crate) fn playback_source(&self, id: &str) -> io::Result<PlaybackSource> {
        // Keep validation, opening and publication under the same lifecycle gate as delete and
        // shutdown. This prevents a late Play from installing a new loopback ticket after close.
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.shutting_down.load(Ordering::Acquire) || self.window_closed.load(Ordering::Acquire)
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "application is shutting down",
            ));
        }
        let path = self.store.playback_path(id)?;
        #[cfg(target_os = "linux")]
        {
            self.revoke_playback();
            let (server, url) = playback::PlaybackServer::start(path)?;
            let mut playback = self
                .playback
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.window_closed.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "window is closed",
                ));
            }
            *playback = Some((id.to_owned(), server));
            Ok(PlaybackSource::Loopback { url })
        }
        #[cfg(not(target_os = "linux"))]
        path.into_os_string()
            .into_string()
            .map(|path| PlaybackSource::File { path })
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "playback path is not Unicode"))
    }

    fn revoke_playback(&self) {
        #[cfg(any(target_os = "linux", test))]
        if let Some((_, server)) = self
            .playback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            server.revoke();
        }
    }

    /// Close-to-tray stops exposing the selected loopback URL immediately; it intentionally
    /// never waits for a streaming worker or takes the lifecycle gate.
    pub(crate) fn on_window_close(&self) {
        self.begin_window_close();
        let _ = self.stop();
        self.revoke_playback();
    }

    pub(crate) fn begin_window_close(&self) {
        self.window_closed.store(true, Ordering::Release);
    }

    pub(crate) fn allow_after_window_restore(&self) {
        self.window_closed.store(false, Ordering::Release);
    }

    fn revoke_playback_id(&self, id: &str) {
        #[cfg(not(any(target_os = "linux", test)))]
        let _ = id;
        #[cfg(any(target_os = "linux", test))]
        {
            let mut active = self
                .playback
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active
                .as_ref()
                .is_some_and(|(active_id, _)| active_id == id)
                && let Some((_, server)) = active.take()
            {
                server.revoke();
            }
        }
    }

    fn fail(&self, message: String) {
        let mut session = self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        session.phase = Phase::Error;
        session.error = Some(message);
        session.stop = None;
    }
}

fn spawn_worker(
    sources: RecordingSources,
    session: Arc<Mutex<SharedSession>>,
    signal: StopSignal,
    mut lease: RecordingLease,
    writer: MeetingWriter,
    selected: [bool; 2],
    start_ns: u64,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("meeting-recorder".to_owned())
        .spawn(move || {
            let result = run_worker(
                &sources, &session, &signal, &mut lease, writer, selected, start_ns,
            );
            let mut state = session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match result {
                Ok(gap_count) => {
                    state.phase = Phase::Idle;
                    state.gap_count = gap_count;
                    state.selected = [false; 2];
                    state.stop = None;
                    state.error = None;
                }
                Err(error) => {
                    state.phase = Phase::Error;
                    state.error = Some(error);
                    state.stop = None;
                }
            }
        })
}

fn run_worker(
    sources: &RecordingSources,
    session: &Arc<Mutex<SharedSession>>,
    signal: &StopSignal,
    lease: &mut RecordingLease,
    mut writer: MeetingWriter,
    selected: [bool; 2],
    start_ns: u64,
) -> Result<u64, String> {
    let mut timeline = MeetingTimeline::new(start_ns, selected);
    let mut interrupted = false;
    let mut failure = None;
    loop {
        for source in 0..2 {
            for _ in 0..MAX_BLOCKS_PER_SOURCE_TICK {
                let Some(block) = lease.read(source) else {
                    break;
                };
                timeline.push(source, &block);
            }
        }
        let now_ns = sources.now_ns();
        let cutoff_ns = signal.cutoff_ns.load(Ordering::Acquire);
        if cutoff_ns != 0 {
            if let Err(error) = timeline.drain(cutoff_ns, true, |frames| writer.append(frames)) {
                interrupted = true;
                failure = Some(error.to_string());
            }
            break;
        }
        if let Err(error) = timeline.drain(now_ns, false, |frames| writer.append(frames)) {
            interrupted = true;
            failure = Some(error.to_string());
            break;
        }
        {
            let mut state = session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.phase == Phase::Recording {
                state.gap_count = timeline.gap_count();
            }
        }
        thread::sleep(POLL_INTERVAL);
    }
    let gaps = timeline.gaps();
    let gap_count = timeline.gap_count();
    if let Err(error) = writer.finish(gaps, gap_count, interrupted) {
        return Err(format!(
            "{}; unable to finalize recording: {error}",
            failure.unwrap_or_else(|| "recording finalization failed".to_owned())
        ));
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(gap_count),
    }
}

fn elapsed_ms(start_ns: u64, now_ns: u64, phase: Phase) -> u64 {
    if start_ns == 0 || phase == Phase::Idle || now_ns <= start_ns {
        0
    } else {
        (now_ns - start_ns) / 1_000_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_engine::RecordingFixture;
    use std::{thread, time::Duration};

    #[test]
    fn stop_and_quit_publish_a_cutoff_and_reject_late_starts() {
        let directory = tempfile::tempdir().expect("private test directory");
        let (taps, _writers) =
            RecordingFixture::pair([48_000, 48_000], [1, 1]).expect("fixture routes");
        let service =
            MeetingService::new(directory.path().join("meetings"), taps.recording_sources())
                .expect("service starts");
        service
            .start(StartRequest {
                you: true,
                remote: true,
            })
            .expect("recording starts");

        // This is the same ordering as a close request racing native quit: Stop never waits for
        // disk work, while shutdown obtains the lifecycle gate and joins the finalizer.
        let closing = service.clone();
        let join = thread::spawn(move || {
            closing.stop();
            closing.shutdown();
        });
        while !service.shutting_down.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            service
                .start(StartRequest {
                    you: true,
                    remote: false,
                })
                .is_err()
        );
        join.join().expect("shutdown joins");
        assert_eq!(service.status().phase, "idle");
        assert!(
            service
                .session
                .lock()
                .expect("session lock")
                .worker
                .is_none()
        );
    }

    #[test]
    fn update_gate_rejects_new_recording_without_permissions() {
        let directory = tempfile::tempdir().expect("private test directory");
        let (taps, _writers) =
            RecordingFixture::pair([48_000, 48_000], [1, 1]).expect("fixture routes");
        let service =
            MeetingService::new(directory.path().join("meetings"), taps.recording_sources())
                .expect("service starts");
        service.block_for_update().expect("idle service can update");
        assert!(
            service
                .start(StartRequest {
                    you: true,
                    remote: false,
                })
                .is_err()
        );
        service.unblock_after_update();
    }

    #[test]
    fn window_close_rejects_late_start_until_restore() {
        let directory = tempfile::tempdir().expect("private test directory");
        let (taps, _writers) = RecordingFixture::pair([48_000, 48_000], [1, 1]).expect("fixture");
        let service =
            MeetingService::new(directory.path().join("meetings"), taps.recording_sources())
                .expect("service");
        service.on_window_close();
        assert!(
            service
                .start(StartRequest {
                    you: true,
                    remote: false
                })
                .is_err()
        );
        service.allow_after_window_restore();
        service
            .start(StartRequest {
                you: true,
                remote: false,
            })
            .expect("restored start");
        service.shutdown();
    }
}
