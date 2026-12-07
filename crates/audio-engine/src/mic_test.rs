//! A short, self-contained microphone test.  This deliberately does not use an
//! [`AudioEngine`] route: recording a test must never alter an active call.

mod clip;
mod io;

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use audio_protocol::DenoiseSettings;
use serde::Serialize;

use crate::voxlock::VoxLockStage;

const MAX_RECORDING_MS: u32 = 8_000;
const COMMAND_CAPACITY: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MicTestPhase {
    #[default]
    Idle,
    Preparing,
    Recording,
    Processing,
    Ready,
    Playing,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MicTestVersion {
    #[default]
    Original,
    Cleaned,
}

/// Stable renderer-facing classifications for opt-in voice-isolation failures.
/// Detailed helper and model errors remain native and never cross the IPC boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MicTestErrorCode {
    VoiceIsolationUnavailable,
    VoiceIsolationFailed,
    InsufficientVoiceAudio,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MicTestStatus {
    pub phase: MicTestPhase,
    pub version: MicTestVersion,
    pub position_ms: u32,
    pub duration_ms: u32,
    pub target_speaker_isolation: bool,
    pub error: Option<String>,
    pub error_code: Option<MicTestErrorCode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicTestAction {
    Finish,
    Play,
    Pause,
    Original,
    Cleaned,
    Discard,
}

impl std::str::FromStr for MicTestAction {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "finish" => Ok(Self::Finish),
            "play" => Ok(Self::Play),
            "pause" => Ok(Self::Pause),
            "original" => Ok(Self::Original),
            "cleaned" => Ok(Self::Cleaned),
            "discard" => Ok(Self::Discard),
            _ => Err("Mic test action is invalid.".to_owned()),
        }
    }
}

/// Thread-owned implementation.  CPAL stream/device values are not required to
/// be `Send`, so they remain entirely on this worker rather than in Tauri state.
pub struct MicTestController {
    commands: SyncSender<Command>,
    session: Arc<Mutex<Session>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// The generation, cancellation token, and user-visible status form one
/// publication boundary.  A worker may only publish while it still owns this
/// exact session; this prevents an old device operation from resurrecting a
/// discarded or replaced test.
struct Session {
    generation: u64,
    revision: u64,
    cancel: Arc<AtomicBool>,
    status: MicTestStatus,
}

enum Command {
    Start {
        input_id: String,
        output_id: String,
        denoise: DenoiseSettings,
        target_speaker_isolation: bool,
        generation: u64,
        cancel: Arc<AtomicBool>,
    },
    Control {
        action: MicTestAction,
        generation: u64,
        revision: u64,
    },
    Shutdown,
}

struct Recording {
    capture: io::Capture,
    output_id: String,
    denoise: DenoiseSettings,
    target_speaker_isolation: bool,
    voice_isolation: Option<VoxLockStage>,
}

struct ClipData {
    original: Arc<[f32]>,
    cleaned: Arc<[f32]>,
    rate: u32,
    output_id: String,
}

impl MicTestController {
    #[must_use]
    pub fn new(model_path: PathBuf) -> Self {
        let (sender, receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        let session = Arc::new(Mutex::new(Session {
            generation: 0,
            revision: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            status: MicTestStatus::default(),
        }));
        let worker_session = Arc::clone(&session);
        let worker = thread::Builder::new()
            .name("openkrisp-mic-test".to_owned())
            .spawn(move || run_worker(receiver, worker_session, model_path))
            .expect("mic test worker thread starts");
        Self {
            commands: sender,
            session,
            worker: Mutex::new(Some(worker)),
        }
    }

    /// Replaces any previous test; one test session exists at a time.
    pub fn start(
        &self,
        input_id: String,
        output_id: String,
        denoise: DenoiseSettings,
    ) -> MicTestStatus {
        self.start_with_target_speaker_isolation(input_id, output_id, denoise, false)
    }

    /// The legacy three-argument wrapper remains the no-isolation smoke path.
    pub fn start_with_target_speaker_isolation(
        &self,
        input_id: String,
        output_id: String,
        denoise: DenoiseSettings,
        target_speaker_isolation: bool,
    ) -> MicTestStatus {
        // A replacement invalidates the previous generation before validation.
        // Otherwise an invalid request could leave an old capture or retained
        // clip alive while its status misleadingly described the new request.
        let (generation, cancel) = self.replace_session(MicTestStatus {
            phase: MicTestPhase::Preparing,
            target_speaker_isolation,
            ..Default::default()
        });
        if let Err(error) = denoise.validate() {
            return set_controller_error_for_generation(
                &self.session,
                Some(generation),
                error.to_string(),
            );
        }
        self.send(Command::Start {
            input_id,
            output_id,
            denoise,
            target_speaker_isolation,
            generation,
            cancel,
        })
    }

    #[must_use]
    pub fn status(&self) -> MicTestStatus {
        snapshot(&self.session)
    }

    pub fn control(&self, action: MicTestAction) -> MicTestStatus {
        if action == MicTestAction::Discard {
            let (generation, revision) = self.invalidate_to_idle();
            // A full mailbox must not turn a successful discard into Error. The
            // worker polls its session token and clears retained PCM even when
            // this wake-up command cannot be queued.
            let _ = self.commands.try_send(Command::Control {
                action,
                generation,
                revision,
            });
            return self.status();
        }
        let (generation, revision) = {
            let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
            session.status = requested_transition(session.status.clone(), action);
            session.revision += 1;
            (session.generation, session.revision)
        };
        self.send(Command::Control {
            action,
            generation,
            revision,
        })
    }

    /// Publishes a validation failure using the same metadata shape as worker
    /// failures, so a subsequent status refresh cannot erase a command error.
    pub fn report_error(&self, error: impl Into<String>) -> MicTestStatus {
        set_controller_error_for_generation(&self.session, None, error.into())
    }

    /// Stops capture/playback and joins its worker. Safe to repeat during exit.
    pub fn shutdown(&self) {
        self.invalidate_to_idle();
        // Exit calls this from a blocking lifecycle task; waiting for bounded queue
        // capacity guarantees Shutdown cannot be dropped behind repeated UI commands.
        let _ = self.commands.send(Command::Shutdown);
        if let Some(worker) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = worker.join();
        }
    }

    fn send(&self, command: Command) -> MicTestStatus {
        let command_generation = match &command {
            Command::Start { generation, .. } | Command::Control { generation, .. } => {
                Some(*generation)
            }
            Command::Shutdown => None,
        };
        match self.commands.try_send(command) {
            Ok(()) => self.status(),
            Err(TrySendError::Full(_)) => set_controller_error_for_generation(
                &self.session,
                command_generation,
                "Mic test is busy; try again.".to_owned(),
            ),
            Err(TrySendError::Disconnected(_)) => set_controller_error_for_generation(
                &self.session,
                command_generation,
                "Mic test worker is unavailable.".to_owned(),
            ),
        }
    }

    fn replace_session(&self, status: MicTestStatus) -> (u64, Arc<AtomicBool>) {
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        session.cancel.store(true, Ordering::Release);
        session.generation += 1;
        session.revision += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        session.cancel = Arc::clone(&cancel);
        session.status = status;
        (session.generation, cancel)
    }

    fn invalidate_to_idle(&self) -> (u64, u64) {
        let mut session = self.session.lock().unwrap_or_else(|p| p.into_inner());
        session.cancel.store(true, Ordering::Release);
        session.generation += 1;
        session.revision += 1;
        session.cancel = Arc::new(AtomicBool::new(true));
        session.status = MicTestStatus::default();
        (session.generation, session.revision)
    }
}

fn requested_transition(mut status: MicTestStatus, action: MicTestAction) -> MicTestStatus {
    match action {
        MicTestAction::Discard => MicTestStatus::default(),
        MicTestAction::Finish if status.phase == MicTestPhase::Recording => {
            status.phase = MicTestPhase::Processing;
            status
        }
        MicTestAction::Play if status.phase == MicTestPhase::Ready => {
            status.phase = MicTestPhase::Playing;
            status.error = None;
            status
        }
        MicTestAction::Pause if status.phase == MicTestPhase::Playing => {
            status.phase = MicTestPhase::Ready;
            status
        }
        MicTestAction::Original => {
            status.version = MicTestVersion::Original;
            status
        }
        MicTestAction::Cleaned => {
            status.version = MicTestVersion::Cleaned;
            status
        }
        _ => status,
    }
}

impl Drop for MicTestController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_worker(receiver: Receiver<Command>, session: Arc<Mutex<Session>>, model_path: PathBuf) {
    let mut recording: Option<Recording> = None;
    let mut clip: Option<ClipData> = None;
    let mut playback: Option<io::Playback> = None;
    let mut active_cancel = Arc::new(AtomicBool::new(true));
    let mut active_generation = 0;
    loop {
        enum Event {
            Command(Command),
            Timeout,
            Disconnected,
        }
        // An idle app in the tray consumes no periodic worker wakeups. Once a
        // stream exists, short polling observes device faults and cancellation.
        let event = if recording.is_none() && playback.is_none() && clip.is_none() {
            match receiver.recv() {
                Ok(command) => Event::Command(command),
                Err(_) => Event::Disconnected,
            }
        } else {
            match receiver.recv_timeout(POLL_INTERVAL) {
                Ok(command) => Event::Command(command),
                Err(mpsc::RecvTimeoutError::Timeout) => Event::Timeout,
                Err(mpsc::RecvTimeoutError::Disconnected) => Event::Disconnected,
            }
        };
        match event {
            Event::Command(Command::Shutdown) | Event::Disconnected => break,
            Event::Timeout => {
                if !session_is_active(&session, active_generation, &active_cancel) {
                    recording = None;
                    playback = None;
                    clip = None;
                    continue;
                }
                if update_poll(
                    &session,
                    active_generation,
                    &active_cancel,
                    &mut recording,
                    &mut playback,
                ) {
                    finish_recording(
                        &session,
                        active_generation,
                        &model_path,
                        &active_cancel,
                        &mut recording,
                        &mut clip,
                        &mut playback,
                    );
                }
            }
            Event::Command(Command::Start {
                input_id,
                output_id,
                denoise,
                target_speaker_isolation,
                generation: command_generation,
                cancel,
            }) => {
                if !session_is_active(&session, command_generation, &cancel) {
                    continue;
                }
                recording = None;
                playback = None;
                clip = None;
                active_cancel = cancel;
                active_generation = command_generation;
                publish(
                    &session,
                    command_generation,
                    &active_cancel,
                    MicTestStatus {
                        phase: MicTestPhase::Preparing,
                        target_speaker_isolation,
                        ..Default::default()
                    },
                );
                // Startup precedes CPAL capture: a failed opt-in can never leave
                // a recorded unisolated clip behind.
                let voice_isolation = if target_speaker_isolation {
                    match VoxLockStage::start_cancellable(&active_cancel) {
                        Ok(stage) => Some(stage),
                        Err(_)
                            if !session_is_active(&session, command_generation, &active_cancel) =>
                        {
                            continue;
                        }
                        Err(_) => {
                            publish_isolation_error(
                                &session,
                                command_generation,
                                &active_cancel,
                                MicTestErrorCode::VoiceIsolationUnavailable,
                            );
                            continue;
                        }
                    }
                } else {
                    None
                };
                match io::Capture::start(&input_id) {
                    Ok(capture) => {
                        if !session_is_active(&session, command_generation, &active_cancel) {
                            // Dropping the stream immediately closes a capture that finished
                            // constructing while Close/Discard was already requested.
                            continue;
                        }
                        recording = Some(Recording {
                            capture,
                            output_id,
                            denoise,
                            target_speaker_isolation,
                            voice_isolation,
                        });
                        publish(
                            &session,
                            command_generation,
                            &active_cancel,
                            MicTestStatus {
                                phase: MicTestPhase::Recording,
                                target_speaker_isolation,
                                ..Default::default()
                            },
                        );
                    }
                    Err(error) => {
                        publish_error(&session, command_generation, &active_cancel, error);
                    }
                }
            }
            Event::Command(Command::Control {
                action,
                generation: command_generation,
                revision: command_revision,
            }) => {
                if command_generation != active_generation
                    || !session_is_active(&session, command_generation, &active_cancel)
                {
                    continue;
                }
                match action {
                    MicTestAction::Discard => {
                        active_cancel.store(true, Ordering::Release);
                        recording = None;
                        playback = None;
                        clip = None;
                    }
                    MicTestAction::Finish => finish_recording(
                        &session,
                        active_generation,
                        &model_path,
                        &active_cancel,
                        &mut recording,
                        &mut clip,
                        &mut playback,
                    ),
                    MicTestAction::Play => start_playback(
                        &session,
                        active_generation,
                        &active_cancel,
                        command_revision,
                        &mut playback,
                        clip.as_ref(),
                    ),
                    MicTestAction::Pause => {
                        let position_ms = playback.as_ref().map_or_else(
                            || snapshot(&session).position_ms,
                            io::Playback::position_ms,
                        );
                        playback = None;
                        let mut next = snapshot(&session);
                        if next.phase == MicTestPhase::Playing {
                            next.phase = MicTestPhase::Ready;
                        }
                        next.position_ms = position_ms;
                        publish_if_revision(
                            &session,
                            active_generation,
                            &active_cancel,
                            command_revision,
                            next,
                        );
                    }
                    MicTestAction::Original | MicTestAction::Cleaned => {
                        let selected = if action == MicTestAction::Cleaned {
                            MicTestVersion::Cleaned
                        } else {
                            MicTestVersion::Original
                        };
                        let mut next = snapshot(&session);
                        next.version = selected;
                        if let Some(player) = playback.as_mut() {
                            player.select(selected == MicTestVersion::Cleaned);
                        }
                        publish_if_revision(
                            &session,
                            active_generation,
                            &active_cancel,
                            command_revision,
                            next,
                        );
                    }
                }
            }
        }
    }
}

fn update_poll(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    recording: &mut Option<Recording>,
    playback: &mut Option<io::Playback>,
) -> bool {
    let mut should_finish = false;
    if let Some(current) = recording.as_ref() {
        if let Err(error) = current.capture.check() {
            *recording = None;
            publish_error(session, generation, cancel, error);
            return false;
        }
        let duration = current.capture.duration_ms().min(MAX_RECORDING_MS);
        let mut next = snapshot(session);
        next.duration_ms = duration;
        publish(session, generation, cancel, next);
        should_finish = current.capture.complete() || duration >= MAX_RECORDING_MS;
    }
    if let Some(current) = playback.as_ref() {
        if let Err(error) = current.check() {
            *playback = None;
            publish_error(session, generation, cancel, error);
            return false;
        }
        let mut next = snapshot(session);
        next.position_ms = current.position_ms();
        if current.complete() {
            *playback = None;
            next.phase = MicTestPhase::Ready;
            next.position_ms = 0;
        }
        publish(session, generation, cancel, next);
    }
    should_finish
}

fn finish_recording(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    model_path: &std::path::Path,
    cancel: &Arc<AtomicBool>,
    recording: &mut Option<Recording>,
    clip: &mut Option<ClipData>,
    playback: &mut Option<io::Playback>,
) {
    if !session_is_active(session, generation, cancel) {
        return;
    }
    let Some(recording) = recording.take() else {
        return;
    };
    let Recording {
        capture,
        output_id,
        denoise,
        target_speaker_isolation,
        mut voice_isolation,
    } = recording;
    *playback = None;
    publish(
        session,
        generation,
        cancel,
        MicTestStatus {
            phase: MicTestPhase::Processing,
            ..snapshot(session)
        },
    );
    match capture.finish() {
        Ok((samples, rate)) => {
            if !session_is_active(session, generation, cancel) {
                return;
            }
            if samples.is_empty() {
                if target_speaker_isolation {
                    publish_isolation_error(
                        session,
                        generation,
                        cancel,
                        MicTestErrorCode::InsufficientVoiceAudio,
                    );
                } else {
                    publish_error(
                        session,
                        generation,
                        cancel,
                        "No microphone audio was captured. Try again.".to_owned(),
                    );
                }
                return;
            }
            let duration_ms = samples
                .len()
                .saturating_mul(1_000)
                .checked_div(rate as usize)
                .unwrap_or(0) as u32;
            let original: Arc<[f32]> = samples.into();
            let cleaned = if target_speaker_isolation {
                let Some(stage) = voice_isolation.as_mut() else {
                    publish_isolation_error(
                        session,
                        generation,
                        cancel,
                        MicTestErrorCode::VoiceIsolationUnavailable,
                    );
                    return;
                };
                match clip::clean_isolated_clip(&original, rate, model_path, denoise, stage, cancel)
                {
                    Ok(cleaned) => Arc::<[f32]>::from(cleaned),
                    Err(clip::IsolatedClipError::InsufficientAudio) => {
                        if !session_is_active(session, generation, cancel) {
                            return;
                        }
                        publish_isolation_error(
                            session,
                            generation,
                            cancel,
                            MicTestErrorCode::InsufficientVoiceAudio,
                        );
                        return;
                    }
                    Err(clip::IsolatedClipError::ProcessingFailed) => {
                        if !session_is_active(session, generation, cancel) {
                            return;
                        }
                        publish_isolation_error(
                            session,
                            generation,
                            cancel,
                            MicTestErrorCode::VoiceIsolationFailed,
                        );
                        return;
                    }
                }
            } else if denoise.enabled {
                match clip::clean_clip(&original, rate, model_path, denoise, cancel) {
                    Ok(cleaned) => Arc::<[f32]>::from(cleaned),
                    Err(error) => {
                        if !session_is_active(session, generation, cancel) {
                            return;
                        }
                        publish_error(session, generation, cancel, error);
                        return;
                    }
                }
            } else {
                Arc::clone(&original)
            };
            *clip = Some(ClipData {
                original,
                cleaned,
                rate,
                output_id,
            });
            if !session_is_active(session, generation, cancel) {
                *clip = None;
                return;
            }
            publish(
                session,
                generation,
                cancel,
                MicTestStatus {
                    phase: MicTestPhase::Ready,
                    duration_ms,
                    target_speaker_isolation,
                    ..Default::default()
                },
            );
        }
        Err(error) => {
            if !session_is_active(session, generation, cancel) {
                return;
            }
            publish_error(session, generation, cancel, error);
        }
    }
}

fn start_playback(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    revision: u64,
    playback: &mut Option<io::Playback>,
    clip: Option<&ClipData>,
) {
    let Some(clip) = clip else {
        return;
    };
    let selected = snapshot(session).version;
    match io::Playback::start(
        &clip.output_id,
        Arc::clone(&clip.original),
        Arc::clone(&clip.cleaned),
        clip.rate,
        selected == MicTestVersion::Cleaned,
        snapshot(session).position_ms,
    ) {
        Ok(player) => {
            *playback = Some(player);
            let mut next = snapshot(session);
            next.phase = MicTestPhase::Playing;
            next.error = None;
            publish_if_revision(session, generation, cancel, revision, next);
        }
        Err(error) => {
            publish_error(session, generation, cancel, error);
        }
    }
}

fn snapshot(session: &Arc<Mutex<Session>>) -> MicTestStatus {
    session
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .status
        .clone()
}

fn session_is_active(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
) -> bool {
    let current = session.lock().unwrap_or_else(|p| p.into_inner());
    current.generation == generation
        && Arc::ptr_eq(&current.cancel, cancel)
        && !cancel.load(Ordering::Acquire)
}

fn publish_if_revision(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    revision: u64,
    next: MicTestStatus,
) -> bool {
    let mut current = session.lock().unwrap_or_else(|p| p.into_inner());
    if current.revision != revision
        || current.generation != generation
        || !Arc::ptr_eq(&current.cancel, cancel)
        || cancel.load(Ordering::Acquire)
    {
        return false;
    }
    current.status = next;
    true
}

fn publish(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    next: MicTestStatus,
) -> bool {
    let mut current = session.lock().unwrap_or_else(|p| p.into_inner());
    if current.generation != generation
        || !Arc::ptr_eq(&current.cancel, cancel)
        || cancel.load(Ordering::Acquire)
    {
        return false;
    }
    current.status = next;
    true
}

fn publish_error(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    error: String,
) -> bool {
    let next = MicTestStatus {
        phase: MicTestPhase::Error,
        error: Some(error),
        error_code: None,
        ..snapshot(session)
    };
    publish(session, generation, cancel, next)
}

fn publish_isolation_error(
    session: &Arc<Mutex<Session>>,
    generation: u64,
    cancel: &Arc<AtomicBool>,
    error_code: MicTestErrorCode,
) -> bool {
    let error = match error_code {
        MicTestErrorCode::VoiceIsolationUnavailable => "Voice isolation is unavailable.",
        MicTestErrorCode::VoiceIsolationFailed => "Voice isolation failed. Try again.",
        MicTestErrorCode::InsufficientVoiceAudio => {
            "Not enough voice audio was captured. Try again."
        }
    };
    let next = MicTestStatus {
        phase: MicTestPhase::Error,
        error: Some(error.to_owned()),
        error_code: Some(error_code),
        ..snapshot(session)
    };
    publish(session, generation, cancel, next)
}

fn set_controller_error_for_generation(
    session: &Arc<Mutex<Session>>,
    generation: Option<u64>,
    error: String,
) -> MicTestStatus {
    let mut current = session.lock().unwrap_or_else(|p| p.into_inner());
    if generation.is_some_and(|generation| generation != current.generation) {
        return current.status.clone();
    }
    let next = MicTestStatus {
        phase: MicTestPhase::Error,
        error: Some(error),
        error_code: None,
        ..current.status.clone()
    };
    current.status = next.clone();
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn requested_actions_have_deterministic_metadata_transitions() {
        let recording = MicTestStatus {
            phase: MicTestPhase::Recording,
            duration_ms: 800,
            ..Default::default()
        };
        assert_eq!(
            requested_transition(recording, MicTestAction::Finish).phase,
            MicTestPhase::Processing
        );

        let ready = MicTestStatus {
            phase: MicTestPhase::Ready,
            version: MicTestVersion::Original,
            duration_ms: 800,
            ..Default::default()
        };
        let playing = requested_transition(ready, MicTestAction::Play);
        assert_eq!(playing.phase, MicTestPhase::Playing);
        let paused = requested_transition(playing, MicTestAction::Pause);
        assert_eq!(paused.phase, MicTestPhase::Ready);
        assert_eq!(
            requested_transition(paused.clone(), MicTestAction::Cleaned).version,
            MicTestVersion::Cleaned
        );
        assert_eq!(
            requested_transition(paused, MicTestAction::Discard),
            MicTestStatus::default()
        );
    }

    #[test]
    fn actions_are_an_explicit_allowlist() {
        assert!("discard".parse::<MicTestAction>().is_ok());
        assert!("restart".parse::<MicTestAction>().is_err());
    }

    #[test]
    fn discard_invalidates_a_queued_start_before_it_can_publish_state() {
        // An empty id is rejected before CPAL device access. This exercises the
        // actual mailbox/generation race without opening a physical microphone.
        let controller = MicTestController::new(denoise_dfn::default_model_path());
        let _ = controller.start("".to_owned(), "".to_owned(), DenoiseSettings::default());
        assert_eq!(
            controller.control(MicTestAction::Discard).phase,
            MicTestPhase::Idle
        );
        thread::sleep(Duration::from_millis(75));
        assert_eq!(controller.status().phase, MicTestPhase::Idle);
        controller.shutdown();
    }

    #[test]
    fn invalid_replacement_invalidates_the_prior_generation_and_keeps_its_requested_mode() {
        let controller = MicTestController::new(denoise_dfn::default_model_path());
        let _ = controller.start("".to_owned(), "".to_owned(), DenoiseSettings::default());
        let invalid = DenoiseSettings {
            attenuation_limit_db: Some(-1.0),
            ..DenoiseSettings::default()
        };
        let status = controller.start_with_target_speaker_isolation(
            "".to_owned(),
            "".to_owned(),
            invalid,
            true,
        );
        assert_eq!(status.phase, MicTestPhase::Error);
        assert!(status.target_speaker_isolation);
        assert_eq!(status.error_code, None);
        thread::sleep(Duration::from_millis(75));
        assert_eq!(controller.status(), status);
        controller.shutdown();
    }

    #[test]
    fn discard_stays_idle_when_a_full_mailbox_delays_old_worker_publication() {
        let token = Arc::new(AtomicBool::new(false));
        let session = Arc::new(Mutex::new(Session {
            generation: 4,
            revision: 2,
            cancel: Arc::clone(&token),
            status: MicTestStatus {
                phase: MicTestPhase::Recording,
                ..Default::default()
            },
        }));
        let (sender, _receiver) = mpsc::sync_channel(1);
        sender.send(Command::Shutdown).unwrap();
        assert!(matches!(
            sender.try_send(Command::Control {
                action: MicTestAction::Discard,
                generation: 5,
                revision: 3,
            }),
            Err(TrySendError::Full(_))
        ));

        {
            let mut current = session.lock().unwrap_or_else(|p| p.into_inner());
            current.cancel.store(true, Ordering::Release);
            current.generation += 1;
            current.revision += 1;
            current.cancel = Arc::new(AtomicBool::new(true));
            current.status = MicTestStatus::default();
        }

        assert!(!publish(
            &session,
            4,
            &token,
            MicTestStatus {
                phase: MicTestPhase::Ready,
                ..Default::default()
            }
        ));
        assert_eq!(snapshot(&session), MicTestStatus::default());
    }

    #[test]
    fn shutdown_drains_a_bounded_command_mailbox() {
        let controller = MicTestController::new(denoise_dfn::default_model_path());
        for _ in 0..(COMMAND_CAPACITY + 2) {
            let _ = controller.control(MicTestAction::Pause);
        }
        controller.shutdown();
        assert!(
            controller
                .worker
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none()
        );
    }

    #[test]
    fn fixture_worker_runs_capture_finish_select_play_pause_and_replay() {
        let controller = MicTestController::new(denoise_dfn::default_model_path());
        controller.start(
            "__mic_test_fixture_input__".to_owned(),
            "__mic_test_fixture_output__".to_owned(),
            DenoiseSettings::default(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while controller.status().phase != MicTestPhase::Ready
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        let ready = controller.status();
        assert_eq!(ready.phase, MicTestPhase::Ready);
        assert!(ready.duration_ms > 0);
        assert_eq!(
            controller.control(MicTestAction::Cleaned).version,
            MicTestVersion::Cleaned
        );
        assert_eq!(
            controller.control(MicTestAction::Play).phase,
            MicTestPhase::Playing
        );
        // Original may be submitted before the worker dequeues Play.  The
        // selection is newer, but Play must still perform its FIFO side effect.
        assert_eq!(
            controller.control(MicTestAction::Original).version,
            MicTestVersion::Original
        );
        // The fixture's virtual callback is not clock-driven, so its cursor is
        // intentionally not used as a timing assertion here.  Pause below
        // verifies the queued playback lifecycle remains valid after the rapid
        // select/play/switch sequence.
        assert_eq!(
            controller.control(MicTestAction::Pause).phase,
            MicTestPhase::Ready
        );
        assert_eq!(
            controller.control(MicTestAction::Original).version,
            MicTestVersion::Original
        );
        assert_eq!(
            controller.control(MicTestAction::Play).phase,
            MicTestPhase::Playing
        );
        controller.shutdown();
    }
}
