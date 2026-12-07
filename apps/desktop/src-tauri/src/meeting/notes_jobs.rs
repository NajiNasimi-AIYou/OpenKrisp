//! Native coordinator for private, on-demand meeting-note extraction.
//!
//! It intentionally accepts only a finalized meeting ID.  Transcript text remains inside the
//! meeting library and the worker owns both cancellation and durable terminal publication.

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

use serde::Serialize;

use super::{
    notes_extraction::{self, InferenceProvider, NoteGroups, NoteItem, NotesError},
    storage::{Store, StoredNotes},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingNotes {
    pub(crate) state: NotesState,
    pub(crate) summary: Vec<NoteItem>,
    pub(crate) decisions: Vec<NoteItem>,
    pub(crate) action_items: Vec<NoteItem>,
    pub(crate) error: Option<NotesError>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum NotesState {
    NotStarted,
    Processing,
    Ready,
    Failed,
}

impl MeetingNotes {
    pub(crate) fn not_started() -> Self {
        Self {
            state: NotesState::NotStarted,
            summary: Vec::new(),
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: None,
        }
    }

    fn processing() -> Self {
        Self {
            state: NotesState::Processing,
            summary: Vec::new(),
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: None,
        }
    }

    fn busy() -> Self {
        Self {
            state: NotesState::NotStarted,
            summary: Vec::new(),
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: Some(NotesError::NotesBusy),
        }
    }

    /// Creates an in-memory terminal response for a preflight failure. Callers use this before
    /// any notes claim or write, so consent/key/provider gates cannot alter cached note data.
    pub(crate) fn failed(error: NotesError) -> Self {
        Self {
            state: NotesState::Failed,
            summary: Vec::new(),
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: Some(error),
        }
    }

    pub(crate) fn failed_for_lifecycle() -> Self {
        Self::failed(NotesError::Interrupted)
    }

    fn stored(notes: StoredNotes) -> Self {
        let state = if notes.error.is_some() {
            NotesState::Failed
        } else {
            NotesState::Ready
        };
        Self {
            state,
            summary: notes.summary,
            decisions: notes.decisions,
            action_items: notes.action_items,
            error: notes.error,
        }
    }
}

#[derive(Default)]
struct Jobs {
    active: HashMap<String, Arc<AtomicBool>>,
    handles: Vec<thread::JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct NotesJobs {
    jobs: Arc<Mutex<Jobs>>,
}

impl NotesJobs {
    pub(crate) fn start(
        &self,
        store: Store,
        id: &str,
        provider: InferenceProvider,
    ) -> Result<MeetingNotes, io::Error> {
        // Existing successful notes are immutable/idempotent from the UI's perspective.
        if let Some(notes) = store.notes(id)?
            && notes.error.is_none()
        {
            return Ok(MeetingNotes::stored(notes));
        }
        if store.notes_input(id).is_err() {
            return Ok(MeetingNotes::failed(NotesError::TranscriptUnavailable));
        }

        let (cancel, claim) = {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            reap_finished(&mut jobs);
            if jobs.active.contains_key(id) {
                return Ok(MeetingNotes::processing());
            }
            if !jobs.active.is_empty() {
                return Ok(MeetingNotes::busy());
            }
            let Some(claim) = store.claim_notes(id)? else {
                return Ok(MeetingNotes::busy());
            };
            // A second process may have completed after the optimistic preflight and before
            // this process acquired the advisory lock. Recheck while owning the claim so ready
            // notes are never regenerated.
            if let Some(notes) = store.notes(id)?
                && notes.error.is_none()
            {
                return Ok(MeetingNotes::stored(notes));
            }
            let cancel = Arc::new(AtomicBool::new(false));
            jobs.active.insert(id.to_owned(), cancel.clone());
            (cancel, claim)
        };

        let jobs = self.clone();
        let worker_id = id.to_owned();
        let worker_store = store.clone();
        let handle = thread::Builder::new()
            .name("meeting-notes".to_owned())
            .spawn(move || {
                let _claim = claim;
                let result = run_job(&worker_store, &worker_id, &provider, &cancel);
                if let Err(error) = result {
                    let failure = if cancel.load(Ordering::Acquire) {
                        NotesError::Interrupted
                    } else {
                        error
                    };
                    let _ = worker_store.write_notes(
                        &worker_id,
                        &StoredNotes {
                            summary: Vec::new(),
                            decisions: Vec::new(),
                            action_items: Vec::new(),
                            error: Some(failure),
                        },
                    );
                }
                jobs.finish(&worker_id);
            })
            .map_err(|error| io::Error::other(format!("could not start notes worker: {error}")))?;
        self.jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .handles
            .push(handle);
        Ok(MeetingNotes::processing())
    }

    pub(crate) fn get(&self, store: &Store, id: &str) -> io::Result<MeetingNotes> {
        if self.is_active(id) || store.notes_active_elsewhere(id)? {
            return Ok(MeetingNotes::processing());
        }
        Ok(store
            .notes(id)?
            .map(MeetingNotes::stored)
            .unwrap_or_else(MeetingNotes::not_started))
    }

    pub(crate) fn cancel_and_join_all(&self) {
        let handles = {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for cancel in jobs.active.values() {
                cancel.store(true, Ordering::Release);
            }
            std::mem::take(&mut jobs.handles)
        };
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

fn run_job(
    store: &Store,
    id: &str,
    provider: &InferenceProvider,
    cancelled: &AtomicBool,
) -> Result<(), NotesError> {
    let segments = store
        .notes_input(id)
        .map_err(|_| NotesError::TranscriptUnavailable)?;
    let NoteGroups {
        summary,
        decisions,
        action_items,
    } = notes_extraction::extract(&segments, provider, cancelled)?;
    if cancelled.load(Ordering::Acquire) {
        return Err(NotesError::Interrupted);
    }
    store
        .write_notes(
            id,
            &StoredNotes {
                summary,
                decisions,
                action_items,
                error: None,
            },
        )
        .map_err(|_| NotesError::Interrupted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{
        storage::{StoredTranscript, TranscriptFailure},
        transcription::{Segment, Source},
    };

    fn finalized(store: &Store) -> String {
        let mut writer = store.begin([true, false]).expect("begin meeting");
        let id = writer.id().to_owned();
        writer.append(&vec![[0, 0]; 48_000]).expect("seed audio");
        writer
            .finish(Vec::new(), 0, false)
            .expect("finalize meeting");
        id
    }

    fn item() -> NoteItem {
        NoteItem {
            text: "Launch agreed".to_owned(),
            segment_index: 0,
            source: Source::You,
            start_ms: 10,
            end_ms: 20,
            owner: None,
            due_date: None,
        }
    }

    #[test]
    fn unavailable_or_empty_saved_transcript_never_starts_network_work() {
        let temporary = tempfile::tempdir().expect("private store");
        let store = Store::new(temporary.path().join("meetings"));
        let id = finalized(&store);
        let jobs = NotesJobs::default();
        let unavailable = jobs
            .start(store.clone(), &id, InferenceProvider::Ollama)
            .expect("notes response");
        assert_eq!(unavailable.state, NotesState::Failed);
        assert_eq!(unavailable.error, Some(NotesError::TranscriptUnavailable));
        assert!(!jobs.is_active(&id));

        store
            .write_transcript(
                &id,
                &StoredTranscript {
                    segments: Vec::new(),
                    error: None,
                },
            )
            .expect("save empty transcript");
        let empty = jobs
            .start(store, &id, InferenceProvider::Ollama)
            .expect("empty response");
        assert_eq!(empty.state, NotesState::Failed);
        assert_eq!(empty.error, Some(NotesError::TranscriptUnavailable));
    }

    #[test]
    fn ready_notes_reopen_and_start_idempotently_without_extracting_again() {
        let temporary = tempfile::tempdir().expect("private store");
        let root = temporary.path().join("meetings");
        let store = Store::new(root.clone());
        let id = finalized(&store);
        store
            .write_notes(
                &id,
                &StoredNotes {
                    summary: vec![item()],
                    decisions: Vec::new(),
                    action_items: Vec::new(),
                    error: None,
                },
            )
            .expect("save ready notes");
        let reopened = Store::new(root);
        let jobs = NotesJobs::default();
        let first = jobs
            .start(reopened.clone(), &id, InferenceProvider::Ollama)
            .expect("idempotent start");
        assert_eq!(first.state, NotesState::Ready);
        assert_eq!(first.summary[0].text, "Launch agreed");
        assert!(!jobs.is_active(&id));
        let second = jobs.get(&reopened, &id).expect("reopened get");
        assert_eq!(second.state, NotesState::Ready);
        assert_eq!(second.summary.len(), 1);
        assert_eq!(second.summary[0].text, first.summary[0].text);
    }

    #[test]
    fn failed_transcript_is_unavailable_even_when_its_segment_file_exists() {
        let temporary = tempfile::tempdir().expect("private store");
        let store = Store::new(temporary.path().join("meetings"));
        let id = finalized(&store);
        store
            .write_transcript(
                &id,
                &StoredTranscript {
                    segments: vec![Segment {
                        source: Source::You,
                        start_ms: 0,
                        end_ms: 1,
                        text: "not usable".to_owned(),
                    }],
                    error: Some(TranscriptFailure::Interrupted),
                },
            )
            .expect("save failed transcript");
        let response = NotesJobs::default()
            .start(store, &id, InferenceProvider::Ollama)
            .expect("notes response");
        assert_eq!(response.state, NotesState::Failed);
        assert_eq!(response.error, Some(NotesError::TranscriptUnavailable));
    }

    #[test]
    fn corrupt_saved_segment_timing_or_source_is_rejected_before_extraction() {
        let temporary = tempfile::tempdir().expect("private store");
        let store = Store::new(temporary.path().join("meetings"));
        let id = finalized(&store);
        for segment in [
            Segment {
                source: Source::You,
                start_ms: 20,
                end_ms: 10,
                text: "reversed".to_owned(),
            },
            Segment {
                source: Source::Remote,
                start_ms: 10,
                end_ms: 20,
                text: "unselected source".to_owned(),
            },
            Segment {
                source: Source::You,
                start_ms: 900,
                end_ms: 1_001,
                text: "past EOF".to_owned(),
            },
        ] {
            store
                .write_transcript(
                    &id,
                    &StoredTranscript {
                        segments: vec![segment],
                        error: None,
                    },
                )
                .expect("save malformed transcript");
            let response = NotesJobs::default()
                .start(store.clone(), &id, InferenceProvider::Ollama)
                .expect("response");
            assert_eq!(response.error, Some(NotesError::TranscriptUnavailable));
        }
    }
}
