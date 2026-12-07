//! Private, on-demand questions over a saved meeting transcript.
//!
//! Unlike notes, answers are never written to the meeting library.  A single bounded worker
//! owns the local-model request and can be revoked by deletion or application shutdown.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
};

use serde::Serialize;

use super::{
    notes_extraction::{self, InferenceProvider, NotesError},
    transcription::{Segment, Source},
};

const MAX_QUESTION_SCALARS: usize = 2_000;

type AskResponse = Result<MeetingAnswer, AskError>;
type StartedJob = (Receiver<AskResponse>, u64, u64);

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum MeetingAnswer {
    Answered {
        answer: String,
        citations: Vec<MeetingCitation>,
    },
    Insufficient {
        citations: Vec<MeetingCitation>,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingCitation {
    pub(crate) segment_index: usize,
    pub(crate) source: Source,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) text: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AskError {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl AskError {
    pub(crate) fn invalid_question() -> Self {
        Self::new(
            "invalidQuestion",
            "Enter a question of at most 2,000 characters.",
        )
    }

    pub(crate) fn transcript_unavailable() -> Self {
        Self::new("transcriptUnavailable", "Transcript is unavailable.")
    }

    pub(crate) fn interrupted() -> Self {
        Self::new("interrupted", "Question answering was interrupted.")
    }

    pub(crate) fn busy() -> Self {
        Self::new("busy", "Another meeting question is already processing.")
    }

    pub(crate) fn processing_failed() -> Self {
        Self::new("processingFailed", "Could not answer the meeting question.")
    }

    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<NotesError> for AskError {
    fn from(error: NotesError) -> Self {
        match error {
            NotesError::TranscriptUnavailable => Self::transcript_unavailable(),
            NotesError::TranscriptTooLarge => Self::new(
                "transcriptTooLarge",
                "The saved transcript is too large to answer safely.",
            ),
            NotesError::ServiceUnavailable => {
                Self::new("serviceUnavailable", "Local Ollama is unavailable.")
            }
            NotesError::ModelMissing => {
                Self::new("modelMissing", "The local notes model is unavailable.")
            }
            NotesError::RemoteModel => {
                Self::new("remoteModel", "Questions require a local Ollama model.")
            }
            NotesError::ProcessingFailed => Self::processing_failed(),
            NotesError::Interrupted => Self::interrupted(),
            NotesError::NotesBusy => Self::busy(),
            NotesError::OpenAiUnavailable => {
                Self::new("openAiUnavailable", "OpenAI is unavailable.")
            }
            NotesError::OpenAiRejected => {
                Self::new("openAiRejected", "OpenAI rejected the request.")
            }
            NotesError::OpenAiKeyRequired => {
                Self::new("openAiKeyRequired", "An OpenAI API key is required.")
            }
            NotesError::OpenAiConsentRequired => {
                Self::new("openAiConsentRequired", "OpenAI use requires consent.")
            }
            NotesError::OpenAiUnsupported => {
                Self::new("openAiUnsupported", "OpenAI notes are not supported.")
            }
        }
    }
}

struct ActiveJob {
    id: String,
    ticket: u64,
    cancelled: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

#[derive(Default)]
struct Jobs {
    active: Option<ActiveJob>,
}

/// Keeps local inference bounded to a single worker. `generation` invalidates a result that
/// completed while a deletion/shutdown request was being processed.
#[derive(Clone, Default)]
pub(crate) struct AskJobs {
    jobs: Arc<Mutex<Jobs>>,
    generation: Arc<AtomicU64>,
    next_ticket: Arc<AtomicU64>,
}

impl AskJobs {
    pub(crate) fn start(
        &self,
        id: &str,
        segments: Vec<Segment>,
        question: String,
        provider: InferenceProvider,
    ) -> Result<StartedJob, AskError> {
        self.reap_finished();
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if jobs.active.is_some() {
            return Err(AskError::busy());
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let generation = self.generation.load(Ordering::Acquire);
        let ticket = self.next_ticket.fetch_add(1, Ordering::AcqRel);
        let handle = thread::Builder::new()
            .name("meeting-ask".to_owned())
            .spawn(move || {
                let result = notes_extraction::answer_question(
                    &segments,
                    &question,
                    &provider,
                    &worker_cancelled,
                )
                .map_err(AskError::from);
                let result = if worker_cancelled.load(Ordering::Acquire) {
                    Err(AskError::interrupted())
                } else {
                    result
                };
                // The receiver is owned by the invoking blocking task. If the webview goes
                // away first, dropping the result is both expected and private.
                let _ = sender.send(result);
            })
            .map_err(|error| {
                AskError::new(
                    "processingFailed",
                    format!("Could not start question worker: {error}"),
                )
            })?;
        jobs.active = Some(ActiveJob {
            id: id.to_owned(),
            ticket,
            cancelled,
            handle,
        });
        Ok((receiver, generation, ticket))
    }

    pub(crate) fn receive(
        &self,
        receiver: Receiver<AskResponse>,
        generation: u64,
        ticket: u64,
    ) -> Result<MeetingAnswer, AskError> {
        let result = receiver
            .recv()
            .map_err(|_| AskError::processing_failed())
            .and_then(|result| result);
        // A sender can publish just before its thread is marked finished. Reclaim the exact
        // ticket unconditionally, so neither a quick completion nor a panic can leave this
        // single-worker service permanently busy.
        self.join_ticket(ticket);
        if self.generation.load(Ordering::Acquire) != generation {
            return Err(AskError::interrupted());
        }
        result
    }

    pub(crate) fn cancel_and_join_all(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let active = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .take();
        if let Some(active) = active {
            active.cancelled.store(true, Ordering::Release);
            let _ = active.handle.join();
        }
    }

    /// Window-close handlers must never wait on model I/O. Keep ownership of the handle so a
    /// second request cannot overlap the cancelled request; the waiting IPC task reaps it.
    pub(crate) fn request_cancel_all(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(active) = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active
            .as_ref()
        {
            active.cancelled.store(true, Ordering::Release);
        }
    }

    pub(crate) fn cancel_and_join_id(&self, id: &str) {
        let active = {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if jobs.active.as_ref().is_some_and(|active| active.id == id) {
                self.generation.fetch_add(1, Ordering::AcqRel);
                jobs.active.take()
            } else {
                None
            }
        };
        if let Some(active) = active {
            active.cancelled.store(true, Ordering::Release);
            let _ = active.handle.join();
        }
    }

    fn reap_finished(&self) {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if jobs
            .active
            .as_ref()
            .is_some_and(|active| active.handle.is_finished())
            && let Some(active) = jobs.active.take()
        {
            let _ = active.handle.join();
        }
    }

    fn join_ticket(&self, ticket: u64) {
        let active = {
            let mut jobs = self
                .jobs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if jobs
                .active
                .as_ref()
                .is_some_and(|active| active.ticket == ticket)
            {
                jobs.active.take()
            } else {
                None
            }
        };
        if let Some(active) = active {
            let _ = active.handle.join();
        }
    }
}

pub(crate) fn validate_question(question: &str) -> Result<&str, AskError> {
    let question = question.trim();
    if question.is_empty() || question.chars().count() > MAX_QUESTION_SCALARS {
        return Err(AskError::invalid_question());
    }
    Ok(question)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn rejects_blank_and_overlong_unicode_questions() {
        assert_eq!(
            validate_question(" \n\t ").unwrap_err().code,
            "invalidQuestion"
        );
        let question = "🙂".repeat(MAX_QUESTION_SCALARS + 1);
        assert_eq!(
            validate_question(&question).unwrap_err().code,
            "invalidQuestion"
        );
        assert_eq!(
            validate_question("  What changed?  ").expect("valid"),
            "What changed?"
        );
    }

    #[test]
    fn error_codes_match_the_renderer_contract() {
        assert_eq!(
            AskError::from(NotesError::TranscriptTooLarge).code,
            "transcriptTooLarge"
        );
        assert_eq!(
            AskError::from(NotesError::ServiceUnavailable).code,
            "serviceUnavailable"
        );
        assert_eq!(
            AskError::from(NotesError::ModelMissing).code,
            "modelMissing"
        );
        assert_eq!(AskError::from(NotesError::RemoteModel).code, "remoteModel");
        assert_eq!(
            AskError::from(NotesError::ProcessingFailed).code,
            "processingFailed"
        );
        assert_eq!(AskError::from(NotesError::Interrupted).code, "interrupted");
    }

    #[test]
    fn window_close_cancels_without_joining_the_active_worker() {
        let jobs = AskJobs::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let handle = thread::spawn(move || {
            while !worker_cancelled.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(1));
            }
        });
        jobs.jobs.lock().expect("job lock").active = Some(ActiveJob {
            id: "meeting".to_owned(),
            ticket: 0,
            cancelled: cancelled.clone(),
            handle,
        });

        jobs.request_cancel_all();
        assert!(cancelled.load(Ordering::Acquire));
        // The active handle remains reserved until a controlled reap/join, preventing a new
        // question from overlapping a cancellation that is still unwinding.
        assert!(jobs.jobs.lock().expect("job lock").active.is_some());
        jobs.cancel_and_join_all();
    }
}
