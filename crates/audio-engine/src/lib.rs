#![forbid(unsafe_code)]

//! Audio route orchestration, physical headless monitoring, and deterministic backend simulation.

#[cfg(feature = "aec-prototype")]
mod aec;
mod alignment;
#[cfg(feature = "aec-prototype")]
pub use aec::{AEC_DELAY_SAMPLES, AecDiagnostics, AecPrototypeConfig, AecSnapshot, AecStatus};
mod application;
mod audio_taps;
mod drift;
mod engine;
mod fake_route;
mod headless;
mod lifecycle;
mod metrics;
mod mic_test;
mod overload;
mod recovery;
mod simulation;
mod snapshot_store;
mod state_machine;
mod transport;
mod voxlock;
mod worker;

pub use alignment::{AudioClockTracker, DuplexDelayEstimate, DuplexDelayTracker};
pub use application::{
    ApplicationPcmError, ApplicationPcmSource, ApplicationPcmWriter, application_pcm_stream,
};
pub use audio_taps::{NativeAudioTaps, RecordingLease, RecordingSources};
#[cfg(feature = "recording-test-support")]
pub use audio_taps::{RecordingFixture, RecordingFixtureWriter};
mod meeting_timeline;
pub use engine::{
    AudioEngine, AudioEngineConfig, AudioEngineHandle, AudioEngineStartError,
    DEFAULT_MODEL_RESOURCE_PATH, EngineCommand, EngineError,
};
pub use fake_route::{SimulatedRoute, SimulationError, SimulationReport};
pub use headless::{
    HeadlessMonitor, HeadlessMonitorConfig, HeadlessMonitorError, HeadlessMonitorSnapshot,
};
pub use meeting_timeline::{MEETING_RATE, MeetingGap, MeetingTimeline};
pub use metrics::RouteMetricsStore;
pub use mic_test::{
    MicTestAction, MicTestController, MicTestErrorCode, MicTestPhase, MicTestStatus, MicTestVersion,
};
pub use recovery::{
    RecoveryAction, RecoveryAttempt, RecoveryBudget, RouteRecoveryPolicy, audio_error_action,
    stream_issue_action,
};
pub use simulation::{
    CallbackEvent, CallbackSchedule, FakeAudioSink, FakeAudioSource, FakeEndpointError,
    FakeEndpointFault, FakeEndpointStats, ScheduledCallback, SimulatedClock,
};
pub use snapshot_store::EngineSnapshotStore;
pub use state_machine::{RouteStateMachine, StateTransitionError};
pub use transport::{
    AudioRingConsumer, AudioRingMetrics, AudioRingMetricsSnapshot, AudioRingProducer,
    AudioTransportError, ReadReport, WriteReport, bounded_audio_ring,
};
pub use worker::{
    PipelineWorkerConfig, PipelineWorkerHandle, PipelineWorkerWake, WorkerCommand,
    WorkerCommandError, WorkerError, WorkerStartError, spawn_pipeline_worker,
};
