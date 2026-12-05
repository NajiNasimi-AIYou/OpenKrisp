//! Bounded, on-demand transcription for finalized private meeting recordings.
//!
//! There is intentionally one native worker at a time. Whisper-style inference has substantial
//! CPU and model-memory cost, so accepting an unbounded set of concurrent renderer requests
//! would make ordinary recording/playback unreliable. A repeated request for the current item is
//! idempotent; a request for another item receives a precise busy error and may be retried.

use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use serde::Serialize;

use super::{
    storage::{Store, StoredTranscript, TranscriptFailure, TranscriptState},
    transcription::{self, Failure, Segment, Source},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingTranscript {
    pub state: TranscriptState,
    pub segments: Vec<Segment>,
    pub error: Option<TranscriptFailure>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TranscriptStartError {
    Busy,
    Other(String),
}

impl std::fmt::Display for TranscriptStartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("Another meeting transcript is already processing."),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl MeetingTranscript {
    fn not_started() -> Self {
        Self {
            state: TranscriptState::NotStarted,
            segments: Vec::new(),
            error: None,
        }
    }

    fn processing() -> Self {
        Self {
            state: TranscriptState::Processing,
            segments: Vec::new(),
            error: None,
        }
    }

    fn from_stored(transcript: StoredTranscript) -> Self {
        let state = if transcript.error.is_some() {
            TranscriptState::Failed
        } else {
            TranscriptState::Ready
        };
        Self {
            state,
            segments: transcript.segments,
            error: transcript.error,
        }
    }
}

#[derive(Default)]
struct Jobs {
    active: HashMap<String, Arc<AtomicBool>>,
    handles: Vec<thread::JoinHandle<()>>,
}

/// Native-only coordinator; it never accepts a renderer-provided filesystem path.
#[derive(Clone, Default)]
pub(crate) struct TranscriptJobs {
    jobs: Arc<Mutex<Jobs>>,
}

impl TranscriptJobs {
    pub(crate) fn start(
        &self,
        store: Store,
        id: &str,
    ) -> Result<MeetingTranscript, TranscriptStartError> {
        // Validate before claiming the scarce worker slot. This also means an arbitrary or
        // deleted ID never creates a job record.
        let _ = store.transcription_input(id).map_err(|error| {
            TranscriptStartError::Other(format!("Recording is unavailable: {error}"))
        })?;
        if let Some(transcript) = store.transcript(id).map_err(|error| {
            TranscriptStartError::Other(format!("Could not load transcript: {error}"))
        })? && transcript.error.is_none()
        {
            return Ok(MeetingTranscript::from_stored(transcript));
        }

        let (cancel, claim) = {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reap_finished(&mut jobs);
            if jobs.active.contains_key(id) {
                return Ok(MeetingTranscript::processing());
            }
            if !jobs.active.is_empty() {
                return Err(TranscriptStartError::Busy);
            }
            let claim = store
                .claim_transcription(id)
                .map_err(|error| {
                    TranscriptStartError::Other(format!(
                        "Could not claim transcript worker: {error}"
                    ))
                })?
                .ok_or(TranscriptStartError::Busy)?;
            let cancel = Arc::new(AtomicBool::new(false));
            jobs.active.insert(id.to_owned(), cancel.clone());
            (cancel, claim)
        };

        // A process crash after this point must never strand a permanent `processing` state.
        // The durable fallback makes the next launch expose a retryable interrupted failure.
        if let Err(error) = store.write_transcript(
            id,
            &StoredTranscript {
                segments: Vec::new(),
                error: Some(TranscriptFailure::Interrupted),
            },
        ) {
            self.finish(id);
            return Err(TranscriptStartError::Other(format!(
                "Could not prepare transcript: {error}"
            )));
        }

        let jobs = self.clone();
        let worker_id = id.to_owned();
        let handle = thread::Builder::new()
            .name("meeting-transcription".to_owned())
            .spawn(move || {
                // Retain the cross-process lock for all inference and terminal publication.
                let _claim = claim;
                let result = run_job(&store, &worker_id, &cancel);
                // A concurrent deletion owns cancellation. Its storage removal is authoritative;
                // a late write simply fails because finalized_directory no longer exists.
                if let Err(error) = result {
                    let failure = if cancel.load(Ordering::Acquire) {
                        TranscriptFailure::Interrupted
                    } else {
                        error.into()
                    };
                    let _ = store.write_transcript(
                        &worker_id,
                        &StoredTranscript {
                            segments: Vec::new(),
                            error: Some(failure),
                        },
                    );
                }
                // A terminal worker owns the claim, so its private derivates can be removed
                // before another instance may retry or delete the meeting.
                let _ = store.clear_transcription_work(&worker_id);
                jobs.finish(&worker_id);
            })
            .map_err(|error| {
                self.finish(id);
                TranscriptStartError::Other(format!("Could not start transcript worker: {error}"))
            })?;
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handles
            .push(handle);
        Ok(MeetingTranscript::processing())
    }

    pub(crate) fn get(&self, store: &Store, id: &str) -> io::Result<MeetingTranscript> {
        // Check persistent validity first so an in-flight deleted ID does not appear to survive.
        let persistent = store.transcript(id)?;
        if self.is_active(id) {
            return Ok(MeetingTranscript::processing());
        }
        Ok(persistent
            .map(MeetingTranscript::from_stored)
            .unwrap_or_else(MeetingTranscript::not_started))
    }

    pub(crate) fn state_for(&self, id: &str, fallback: TranscriptState) -> TranscriptState {
        if self.is_active(id) {
            TranscriptState::Processing
        } else {
            fallback
        }
    }

    pub(crate) fn cancel_all(&self) {
        for cancel in self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .values()
        {
            cancel.store(true, Ordering::Release);
        }
    }

    /// Used only by controlled shutdown/update paths. The inference implementation kills and
    /// waits for a currently spawned whisper child when it observes cancellation, so joining here
    /// ensures no child outlives the native process transition.
    pub(crate) fn cancel_and_join_all(&self) {
        self.cancel_all();
        let handles = std::mem::take(
            &mut self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .handles,
        );
        for handle in handles {
            let _ = handle.join();
        }
    }

    pub(crate) fn is_active(&self, id: &str) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .contains_key(id)
    }

    fn finish(&self, id: &str) {
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .remove(id);
    }
}

fn reap_finished(jobs: &mut Jobs) {
    let mut running = Vec::with_capacity(jobs.handles.len());
    for handle in std::mem::take(&mut jobs.handles) {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            running.push(handle);
        }
    }
    jobs.handles = running;
}

fn run_job(store: &Store, id: &str, cancelled: &AtomicBool) -> Result<(), Failure> {
    let (duration_ms, paths) = store
        .transcription_input(id)
        .map_err(|_| Failure::Interrupted)?;
    if cancelled.load(Ordering::Acquire) {
        return Err(Failure::Interrupted);
    }
    let tracks = paths
        .into_iter()
        .enumerate()
        .filter_map(|(index, path)| {
            path.map(|path| {
                (
                    if index == 0 {
                        Source::You
                    } else {
                        Source::Remote
                    },
                    path,
                )
            })
        })
        .collect::<Vec<(Source, PathBuf)>>();
    let model_dir = store.model_dir();
    let work_dir = store
        .prepare_transcription_work(id)
        .map_err(|_| Failure::ProcessingFailed)?;
    let segments =
        transcription::transcribe(&tracks, duration_ms, &model_dir, &work_dir, cancelled)?;
    if cancelled.load(Ordering::Acquire) {
        return Err(Failure::Interrupted);
    }
    store
        .write_transcript(
            id,
            &StoredTranscript {
                segments,
                error: None,
            },
        )
        .map_err(|_| Failure::Interrupted)
}

impl From<Failure> for TranscriptFailure {
    fn from(value: Failure) -> Self {
        match value {
            Failure::CliMissing => Self::CliMissing,
            Failure::ModelMissing => Self::ModelMissing,
            Failure::ProcessingFailed => Self::ProcessingFailed,
            Failure::Interrupted => Self::Interrupted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finalized(store: &Store) -> String {
        let writer = store.begin([true, false]).expect("begin meeting");
        let id = writer.id().to_owned();
        writer
            .finish(Vec::new(), 0, false)
            .expect("finalize meeting");
        id
    }

    #[test]
    fn competing_job_returns_typed_busy_without_persisting_a_second_row_state() {
        let temporary = tempfile::tempdir().expect("private store");
        let store = Store::new(temporary.path().join("meetings"));
        let active_id = finalized(&store);
        let competing_id = finalized(&store);
        let jobs = TranscriptJobs::default();
        jobs.jobs
            .lock()
            .expect("jobs lock")
            .active
            .insert(active_id, Arc::new(AtomicBool::new(false)));

        assert!(matches!(
            jobs.start(store.clone(), &competing_id),
            Err(TranscriptStartError::Busy)
        ));
        assert!(
            store
                .transcript(&competing_id)
                .expect("read transcript")
                .is_none(),
            "busy rejection does not create an interrupted/failed artifact"
        );
    }
}
