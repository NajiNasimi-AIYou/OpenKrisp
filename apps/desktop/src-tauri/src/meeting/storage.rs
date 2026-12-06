//! Private, crash-recoverable on-disk storage for local meeting recordings.
//!
//! A session directory is deliberately a small, fixed-format library entry.  In
//! particular, callers can never turn an ID into an arbitrary path.

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use audio_engine::MeetingGap;
use serde::{Deserialize, Serialize};

use super::notes_extraction::{NoteItem, NotesError};
use super::transcription::Segment;

const HEADER_LEN: u64 = 44;
const RATE: u32 = 48_000;
const MAX_DATA_BYTES: u64 = u32::MAX as u64 - 36;
const WAVS: [&str; 3] = ["you.wav", "remote.wav", "playback.wav"];
const ACTIVE: &str = "active.json";
const ACTIVE_LOCK: &str = ".active.lock";
const SUMMARY: &str = "summary.json";
const SUMMARY_RESERVE: &str = ".summary.reserve";
const TRANSCRIPT: &str = "transcript.json";
const TRANSCRIPT_STATE: &str = "transcript-state.json";
const TRANSCRIPT_OPERATION_LOCK: &str = ".transcripts.lock";
const TRANSCRIPT_JOB_LOCK: &str = ".transcript.job.lock";
const TRANSCRIPTION_WORK: &str = ".transcription-work";
const NOTES: &str = "notes.json";
const NOTES_JOB_LOCK: &str = ".notes.job.lock";
// This bounds the serialized sidecar before serde can allocate transcript strings for Ask. It
// deliberately leaves room for escaped 128 KiB text plus supported segment metadata.
const MAX_ASK_TRANSCRIPT_JSON_BYTES: u64 = 4 * 1024 * 1024;
const WRITE_CHUNK_FRAMES: usize = 4096;

#[derive(Clone)]
pub(crate) struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    root: PathBuf,
    active: Mutex<HashSet<String>>,
    /// Serializes transcript publication with deletion. A transcript write can therefore never
    /// recreate an entry after its delete has completed.
    transcript_operation: Mutex<()>,
    #[cfg(test)]
    fail_next_summary: std::sync::atomic::AtomicBool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredNotes {
    pub summary: Vec<NoteItem>,
    pub decisions: Vec<NoteItem>,
    pub action_items: Vec<NoteItem>,
    pub error: Option<NotesError>,
}

/// Information safe to pass to the renderer; it intentionally contains no path.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MeetingSummary {
    pub id: String,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub you: bool,
    pub remote: bool,
    pub incomplete: bool,
    pub gaps: Vec<MeetingGap>,
    pub gap_count: u64,
    #[serde(default)]
    pub transcript_state: TranscriptState,
}

/// A deliberately small public state carried in meeting summaries. Transcript contents remain
/// in their own private file and are fetched only for an explicitly selected meeting.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TranscriptState {
    #[default]
    NotStarted,
    Processing,
    Ready,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredTranscript {
    pub segments: Vec<Segment>,
    pub error: Option<TranscriptFailure>,
}

/// Kept separately so recording-list polling never has to deserialize potentially large text.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTranscriptState {
    error: Option<TranscriptFailure>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TranscriptFailure {
    CliMissing,
    ModelMissing,
    ProcessingFailed,
    Interrupted,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveSession {
    id: String,
    started_at_ms: u64,
    you: bool,
    remote: bool,
}

pub(crate) struct MeetingWriter {
    store: Store,
    id: String,
    started_at_ms: u64,
    selected: [bool; 2],
    files: [File; 3],
    // Kept open for the entire session so another Store/process cannot recover
    // the durable active entry while this writer is using it.
    active_lock: File,
    pcm_bytes: [Vec<u8>; 3],
    append_failed: bool,
}

impl Store {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                root,
                active: Mutex::new(HashSet::new()),
                transcript_operation: Mutex::new(()),
                #[cfg(test)]
                fail_next_summary: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    pub(crate) fn begin(&self, selected: [bool; 2]) -> io::Result<MeetingWriter> {
        self.ensure_root()?;
        let started_at_ms = now_ms()?;
        let id = Self::new_id()?;
        let directory = self.entry_path(&id)?;
        fs::create_dir(&directory)?;
        private_dir(&directory)?;

        let active = ActiveSession {
            id: id.clone(),
            started_at_ms,
            you: selected[0],
            remote: selected[1],
        };
        // Acquire before publishing the marker: a second Store can never observe
        // an apparently recoverable session while this writer is becoming active.
        let active_lock = match open_active_lock(&directory) {
            Ok(lock) => lock,
            Err(error) => {
                let _ = fs::remove_dir(&directory);
                return Err(error);
            }
        };
        if let Err(error) = write_json_private(&directory.join(ACTIVE), &active) {
            drop(active_lock);
            let _ = fs::remove_file(directory.join(ACTIVE_LOCK));
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
        // This already-valid fallback lives in blocks allocated at begin(). If a
        // final manifest allocation fails, renaming it needs no new data blocks.
        let reserve = MeetingSummary {
            id: id.clone(),
            started_at_ms,
            duration_ms: 0,
            you: selected[0],
            remote: selected[1],
            incomplete: true,
            gaps: Vec::new(),
            gap_count: 0,
            transcript_state: TranscriptState::NotStarted,
        };
        if let Err(error) = write_json_private(&directory.join(SUMMARY_RESERVE), &reserve) {
            drop(active_lock);
            let _ = fs::remove_file(directory.join(ACTIVE_LOCK));
            let _ = remove_entry_contents(&directory);
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
        let files = match create_wavs(&directory) {
            Ok(files) => files,
            Err(error) => {
                drop(active_lock);
                let _ = fs::remove_file(directory.join(ACTIVE_LOCK));
                let _ = remove_entry_contents(&directory);
                let _ = fs::remove_dir(&directory);
                return Err(error);
            }
        };
        self.inner
            .active
            .lock()
            .map_err(lock_error)?
            .insert(id.clone());
        Ok(MeetingWriter {
            store: self.clone(),
            id,
            started_at_ms,
            selected,
            files,
            active_lock,
            pcm_bytes: std::array::from_fn(|_| Vec::with_capacity(WRITE_CHUNK_FRAMES * 2)),
            append_failed: false,
        })
    }

    /// Repair sessions left by a previous process.  The service calls this once,
    /// before beginning any new recording; live IDs are explicitly skipped.
    pub(crate) fn recover(&self) -> io::Result<()> {
        self.ensure_root()?;
        for entry in fs::read_dir(&self.inner.root)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if !ty.is_dir() || ty.is_symlink() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) || self.is_active(&id)? {
                continue;
            }
            let directory = entry.path();
            let active_path = directory.join(ACTIVE);
            let summary_path = directory.join(SUMMARY);
            if summary_path.exists() {
                if !symlink_or_missing(&summary_path)?
                    && read_json::<MeetingSummary>(&summary_path).is_ok()
                {
                    // A crash after publishing summary but before cleanup is a
                    // finalized entry, provided no live writer owns its lock.
                    if !symlink_or_missing(&active_path)?
                        || directory.join(ACTIVE_LOCK).exists()
                        || directory.join(SUMMARY_RESERVE).exists()
                    {
                        let Some(lock) = (match acquire_recovery_lock(&directory) {
                            Ok(lock) => lock,
                            Err(_) => continue,
                        }) else {
                            continue;
                        };
                        let active_removed = symlink_or_missing(&active_path)?
                            || fs::remove_file(&active_path).is_ok();
                        if active_removed && lock.unlock().is_ok() {
                            let _ = fs::remove_file(directory.join(ACTIVE_LOCK));
                            let _ = fs::remove_file(directory.join(SUMMARY_RESERVE));
                        }
                    }
                    let _ = cleanup_stale_transcription_work(&directory);
                    continue;
                }
                // A torn/invalid manifest must not permanently hide an otherwise
                // recoverable entry. Symlinks remain rejected rather than removed.
                if symlink_or_missing(&summary_path)? {
                    continue;
                }
                if fs::remove_file(&summary_path).is_err() {
                    continue;
                }
            }
            if symlink_or_missing(&active_path)? {
                continue;
            }
            let Some(recovery_lock) = (match acquire_recovery_lock(&directory) {
                Ok(lock) => lock,
                Err(_) => continue,
            }) else {
                continue;
            };
            let active: ActiveSession = match read_json(&active_path) {
                Ok(active) => active,
                Err(_) => continue,
            };
            if active.id != id {
                continue;
            }
            let frames = match repair_prefix(&directory) {
                Ok(frames) => frames,
                Err(_) => continue,
            };
            let summary = MeetingSummary {
                id,
                started_at_ms: active.started_at_ms,
                duration_ms: frames * 1_000 / RATE as u64,
                you: active.you,
                remote: active.remote,
                incomplete: true,
                gaps: Vec::new(),
                gap_count: 0,
                transcript_state: TranscriptState::NotStarted,
            };
            if write_json_private(&summary_path, &summary).is_err() {
                continue;
            }
            if fs::remove_file(active_path).is_err() {
                continue;
            }
            if recovery_lock.unlock().is_err() {
                continue;
            }
            let _ = fs::remove_file(directory.join(ACTIVE_LOCK));
            let _ = fs::remove_file(directory.join(SUMMARY_RESERVE));
            let _ = cleanup_stale_transcription_work(&directory);
        }
        Ok(())
    }

    pub(crate) fn list(&self) -> io::Result<Vec<MeetingSummary>> {
        self.ensure_root()?;
        let mut result = Vec::new();
        for entry in fs::read_dir(&self.inner.root)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if !ty.is_dir() || ty.is_symlink() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !valid_id(&id) || self.is_active(&id)? {
                continue;
            }
            let summary_path = entry.path().join(SUMMARY);
            if symlink_or_missing(&summary_path)? {
                continue;
            }
            let mut summary: MeetingSummary = match read_json(&summary_path) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if summary.id == id && valid_wavs(&entry.path())? {
                // The preallocated fallback manifest is deliberately conservative
                // (duration zero). Once its WAV headers are repaired, derive the
                // trustworthy prefix duration from their synchronized file sizes.
                if summary.incomplete && summary.duration_ms == 0 {
                    summary.duration_ms =
                        complete_prefix_frames(&entry.path())? * 1_000 / RATE as u64;
                }
                summary.transcript_state = self.transcript_state(&entry.path())?;
                result.push(summary);
            }
        }
        result.sort_by_key(|summary| std::cmp::Reverse(summary.started_at_ms));
        Ok(result)
    }

    pub(crate) fn delete(&self, id: &str) -> io::Result<()> {
        let _operation = self.inner.transcript_operation.lock().map_err(lock_error)?;
        let _process_lock = self.transcript_operation_lock()?;
        let directory = self.finalized_directory(id)?;
        // Retain this descriptor through removal. A competing claimer holds the same
        // cross-process operation gate while opening it, so it cannot enter the directory
        // after this acquisition but before removal.
        let notes_lock = open_notes_lock(&directory, true)?;
        match notes_lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "notes job is still running",
                ));
            }
            Err(error) => return Err(error.into()),
        }
        cleanup_stale_transcription_work(&directory)?;
        remove_entry_contents(&directory)?;
        fs::remove_dir(directory)
    }

    /// Resolves the only native paths accepted by the transcription worker. The caller supplies
    /// an opaque library ID, never a path, and the same finalized-entry checks used by playback
    /// guard against traversal and symlink substitution.
    pub(crate) fn transcription_input(&self, id: &str) -> io::Result<(u64, [Option<PathBuf>; 2])> {
        let directory = self.finalized_directory(id)?;
        let summary: MeetingSummary = read_json(&directory.join(SUMMARY))?;
        Ok((
            summary.duration_ms,
            [
                summary.you.then(|| directory.join("you.wav")),
                summary.remote.then(|| directory.join("remote.wav")),
            ],
        ))
    }

    pub(crate) fn model_dir(&self) -> PathBuf {
        self.inner
            .root
            .parent()
            .map(|parent| parent.join("models"))
            // `ensure_root` already rejects a root without a parent, but keep this native-only
            // fallback total for a manually constructed Store in tests.
            .unwrap_or_else(|| PathBuf::from("models"))
    }

    pub(crate) fn transcript(&self, id: &str) -> io::Result<Option<StoredTranscript>> {
        let directory = self.finalized_directory(id)?;
        let path = directory.join(TRANSCRIPT);
        if symlink_or_missing(&path)? {
            return Ok(None);
        }
        read_json(&path).map(Some)
    }

    pub(crate) fn notes(&self, id: &str) -> io::Result<Option<StoredNotes>> {
        let directory = self.finalized_directory(id)?;
        let path = directory.join(NOTES);
        if symlink_or_missing(&path)? {
            return Ok(None);
        }
        let notes: StoredNotes = read_json(&path)?;
        validate_note_items(&directory, &notes.summary)?;
        validate_note_items(&directory, &notes.decisions)?;
        validate_note_items(&directory, &notes.action_items)?;
        Ok(Some(notes))
    }

    pub(crate) fn write_notes(&self, id: &str, notes: &StoredNotes) -> io::Result<()> {
        let _operation = self.inner.transcript_operation.lock().map_err(lock_error)?;
        let _process_lock = self.transcript_operation_lock()?;
        let directory = self.finalized_directory(id)?;
        clear_stale_notes_temp(&directory)?;
        validate_note_items(&directory, &notes.summary)?;
        validate_note_items(&directory, &notes.decisions)?;
        validate_note_items(&directory, &notes.action_items)?;
        write_json_private(&directory.join(NOTES), notes)
    }

    /// Notes are generated exclusively from a nonempty saved transcript. The renderer never
    /// provides transcript text or a path.
    pub(crate) fn notes_input(&self, id: &str) -> io::Result<Vec<Segment>> {
        let transcript = self
            .transcript(id)?
            .ok_or_else(|| invalid("transcript unavailable"))?;
        if transcript.error.is_some() || transcript.segments.is_empty() {
            return Err(invalid("transcript unavailable"));
        }
        let directory = self.finalized_directory(id)?;
        validate_segments(&directory, &transcript.segments)?;
        Ok(transcript.segments)
    }

    /// Ask has a stricter read path than notes: reject an unexpectedly large serialized sidecar
    /// before deserialization. The renderer still supplies only an ID; this never changes the
    /// existing transcript or notes readers.
    pub(crate) fn ask_input(&self, id: &str) -> Result<Vec<Segment>, NotesError> {
        let directory = self
            .finalized_directory(id)
            .map_err(|_| NotesError::TranscriptUnavailable)?;
        let path = directory.join(TRANSCRIPT);
        if symlink_or_missing(&path).map_err(|_| NotesError::TranscriptUnavailable)? {
            return Err(NotesError::TranscriptUnavailable);
        }
        let transcript: StoredTranscript = read_json_bounded(&path, MAX_ASK_TRANSCRIPT_JSON_BYTES)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::FileTooLarge {
                    NotesError::TranscriptTooLarge
                } else {
                    NotesError::TranscriptUnavailable
                }
            })?;
        if transcript.error.is_some() || transcript.segments.is_empty() {
            return Err(NotesError::TranscriptUnavailable);
        }
        validate_segments(&directory, &transcript.segments)
            .map_err(|_| NotesError::TranscriptUnavailable)?;
        Ok(transcript.segments)
    }

    pub(crate) fn claim_notes(&self, id: &str) -> io::Result<Option<File>> {
        let _operation = self.inner.transcript_operation.lock().map_err(lock_error)?;
        let _process_lock = self.transcript_operation_lock()?;
        let directory = self.finalized_directory(id)?;
        clear_stale_notes_temp(&directory)?;
        let file = open_notes_lock(&directory, true)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn notes_active_elsewhere(&self, id: &str) -> io::Result<bool> {
        let _operation = self.inner.transcript_operation.lock().map_err(lock_error)?;
        let _process_lock = self.transcript_operation_lock()?;
        let directory = self.finalized_directory(id)?;
        let file = match open_notes_lock(&directory, false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => {
                file.unlock()?;
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn write_transcript(
        &self,
        id: &str,
        transcript: &StoredTranscript,
    ) -> io::Result<()> {
        let _operation = self.inner.transcript_operation.lock().map_err(lock_error)?;
        let _process_lock = self.transcript_operation_lock()?;
        let directory = self.finalized_directory(id)?;
        write_json_private(&directory.join(TRANSCRIPT), transcript)?;
        write_json_private(
            &directory.join(TRANSCRIPT_STATE),
            &StoredTranscriptState {
                error: transcript.error,
            },
        )
    }

    /// Cross-process job claim. The returned OS lock remains held by the worker until it has
    /// committed its terminal transcript record; a process crash releases it automatically.
    pub(crate) fn claim_transcription(&self, id: &str) -> io::Result<Option<File>> {
        let directory = self.finalized_directory(id)?;
        let path = directory.join(TRANSCRIPT_JOB_LOCK);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        private_file(&file)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Creates an app-private fixed scratch directory only after the worker has claimed this
    /// entry. Reusing a fixed location makes crash leftovers recoverable without exposing an OS
    /// temporary path or allowing old text/audio derivatives to survive deletion.
    pub(crate) fn prepare_transcription_work(&self, id: &str) -> io::Result<PathBuf> {
        let directory = self.finalized_directory(id)?;
        clear_transcription_work(&directory)?;
        let work = directory.join(TRANSCRIPTION_WORK);
        create_private_directory(&work)?;
        Ok(work)
    }

    pub(crate) fn clear_transcription_work(&self, id: &str) -> io::Result<()> {
        let directory = self.finalized_directory(id)?;
        clear_transcription_work(&directory)
    }

    fn transcript_state(&self, directory: &Path) -> io::Result<TranscriptState> {
        let state_path = directory.join(TRANSCRIPT_STATE);
        if !symlink_or_missing(&state_path)? {
            let state: StoredTranscriptState = match read_json(&state_path) {
                Ok(state) => state,
                Err(_) => return Ok(TranscriptState::Failed),
            };
            return Ok(if state.error.is_some() {
                TranscriptState::Failed
            } else {
                TranscriptState::Ready
            });
        }
        // Upgrade compatibility for an artifact written by an older build without the tiny
        // marker. New writes always take the cheap path above.
        let path = directory.join(TRANSCRIPT);
        if symlink_or_missing(&path)? {
            return Ok(TranscriptState::NotStarted);
        }
        let transcript: StoredTranscript = match read_json(&path) {
            Ok(transcript) => transcript,
            Err(_) => return Ok(TranscriptState::Failed),
        };
        Ok(if transcript.error.is_some() {
            TranscriptState::Failed
        } else {
            TranscriptState::Ready
        })
    }

    fn transcript_operation_lock(&self) -> io::Result<File> {
        self.ensure_root()?;
        let path = self.inner.root.join(TRANSCRIPT_OPERATION_LOCK);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        private_file(&file)?;
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn playback_path(&self, id: &str) -> io::Result<PathBuf> {
        let directory = self.finalized_directory(id)?;
        let playback = directory.join("playback.wav");
        let metadata = fs::symlink_metadata(&playback)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(invalid("playback file is not a regular library file"));
        }
        Ok(playback)
    }

    fn finalized_directory(&self, id: &str) -> io::Result<PathBuf> {
        self.ensure_root()?;
        if !valid_id(id) || self.is_active(id)? {
            return Err(invalid("unknown meeting ID"));
        }
        let directory = self.entry_path(id)?;
        let metadata =
            fs::symlink_metadata(&directory).map_err(|_| invalid("unknown meeting ID"))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(invalid("invalid meeting directory"));
        }
        let summary = directory.join(SUMMARY);
        if symlink_or_missing(&summary)? {
            return Err(invalid("meeting is not finalized"));
        }
        let parsed: MeetingSummary =
            read_json(&summary).map_err(|_| invalid("invalid meeting summary"))?;
        if parsed.id != id || !valid_wavs(&directory)? {
            return Err(invalid("invalid meeting entry"));
        }
        Ok(directory)
    }

    fn ensure_root(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.inner.root) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(invalid("meeting root is not a directory"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = self
                    .inner
                    .root
                    .parent()
                    .ok_or_else(|| invalid("meeting root has no parent"))?;
                ensure_private_directory_tree(parent)?;
                create_private_directory(&self.inner.root)?;
            }
            Err(error) => return Err(error),
        }
        private_dir(&self.inner.root)?;
        Ok(())
    }

    fn entry_path(&self, id: &str) -> io::Result<PathBuf> {
        if !valid_id(id) {
            return Err(invalid("invalid meeting ID"));
        }
        Ok(self.inner.root.join(id))
    }

    fn new_id() -> io::Result<String> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        // Keep the established restricted filename grammar: 32 lowercase hex
        // characters, split for readability, with no timestamp predictability.
        let hex = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(format!("m-{}-{}", &hex[..16], &hex[16..]))
    }

    fn is_active(&self, id: &str) -> io::Result<bool> {
        Ok(self.inner.active.lock().map_err(lock_error)?.contains(id))
    }
}

/// Create only the missing portion of an application-private directory tree.
/// Each component is checked with `symlink_metadata` before being used, so a
/// fresh profile cannot redirect recordings through a renderer-created symlink.
fn ensure_private_directory_tree(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        match fs::symlink_metadata(cursor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(invalid("meeting parent is not a directory"));
                }
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(cursor.to_path_buf());
                cursor = cursor
                    .parent()
                    .ok_or_else(|| invalid("missing filesystem ancestor"))?;
            }
            Err(error) => return Err(error),
        }
    }
    for directory in missing.iter().rev() {
        create_private_directory(directory)?;
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => private_dir(path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(invalid("meeting directory is not a directory"));
            }
            private_dir(path)
        }
        Err(error) => Err(error),
    }
}

impl MeetingWriter {
    #[cfg(test)]
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn append(&mut self, frames: &[[i16; 2]]) -> io::Result<()> {
        if self.append_failed {
            return Err(io::Error::other("recording writer previously failed"));
        }
        let current = common_frames(&self.files)?;
        if current + frames.len() as u64 > MAX_DATA_BYTES / 2 {
            self.append_failed = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "WAV recording reached RIFF capacity",
            ));
        }
        for chunk in frames.chunks(WRITE_CHUNK_FRAMES) {
            for bytes in &mut self.pcm_bytes {
                bytes.clear();
            }
            for frame in chunk {
                let you = if self.selected[0] { frame[0] } else { 0 };
                let remote = if self.selected[1] { frame[1] } else { 0 };
                let mix = match self.selected {
                    [true, true] => ((you as i32 + remote as i32) / 2) as i16,
                    [true, false] => you,
                    [false, true] => remote,
                    [false, false] => 0,
                };
                for (bytes, sample) in self.pcm_bytes.iter_mut().zip([you, remote, mix]) {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            for (file, bytes) in self.files.iter_mut().zip(&self.pcm_bytes) {
                if let Err(error) = file.write_all(bytes) {
                    self.append_failed = true;
                    let _ = self.repair_current_prefix();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(
        mut self,
        gaps: Vec<MeetingGap>,
        gap_count: u64,
        interrupted: bool,
    ) -> io::Result<MeetingSummary> {
        let directory = self.store.entry_path(&self.id)?;
        let frames = self.repair_current_prefix()?;
        let summary = MeetingSummary {
            id: self.id.clone(),
            started_at_ms: self.started_at_ms,
            duration_ms: frames * 1_000 / RATE as u64,
            you: self.selected[0],
            remote: self.selected[1],
            incomplete: interrupted || self.append_failed,
            gaps,
            gap_count,
            transcript_state: TranscriptState::NotStarted,
        };
        let manifest_result = self.store.write_summary(&directory.join(SUMMARY), &summary);
        let published = if manifest_result.is_ok() {
            let _ = fs::remove_file(directory.join(SUMMARY_RESERVE));
            summary.clone()
        } else {
            // The reserve is a complete conservative manifest written before PCM.
            // Rename is metadata-only and keeps a repaired prefix accessible even
            // when the filesystem cannot allocate a new manifest block.
            fs::rename(directory.join(SUMMARY_RESERVE), directory.join(SUMMARY))?;
            MeetingSummary {
                incomplete: true,
                transcript_state: TranscriptState::NotStarted,
                ..summary.clone()
            }
        };
        {
            fs::remove_file(directory.join(ACTIVE))?;
            self.active_lock.unlock()?;
            fs::remove_file(directory.join(ACTIVE_LOCK))?;
        }
        self.store
            .inner
            .active
            .lock()
            .map_err(lock_error)?
            .remove(&self.id);
        Ok(published)
    }

    fn repair_current_prefix(&mut self) -> io::Result<u64> {
        // `File` is unbuffered: querying its length and truncating to the common
        // complete-frame prefix does not allocate more blocks after ENOSPC.
        let frames = common_frames(&self.files)?;
        for file in &mut self.files {
            repair_open_wav(file, frames)?;
        }
        Ok(frames)
    }
}

impl Store {
    fn write_summary(&self, path: &Path, summary: &MeetingSummary) -> io::Result<()> {
        #[cfg(test)]
        if self
            .inner
            .fail_next_summary
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::other("injected summary write failure"));
        }
        write_json_private(path, summary)
    }

    #[cfg(test)]
    fn fail_next_summary(&self) {
        self.inner
            .fail_next_summary
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Drop for MeetingWriter {
    fn drop(&mut self) {
        if let Ok(mut active) = self.store.inner.active.lock() {
            active.remove(&self.id);
        }
    }
}

fn open_active_lock(directory: &Path) -> io::Result<File> {
    let path = directory.join(ACTIVE_LOCK);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    private_file(&file)?;
    file.lock()?;
    Ok(file)
}

/// Acquires and retains a stale session lock through recovery. A lock held by a
/// live writer returns `None`; a crash leaves an acquirable lock file behind.
fn acquire_recovery_lock(directory: &Path) -> io::Result<Option<File>> {
    let path = directory.join(ACTIVE_LOCK);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(invalid("invalid active meeting lock"));
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn create_wavs(directory: &Path) -> io::Result<[File; 3]> {
    let mut files = Vec::with_capacity(3);
    for name in WAVS {
        let path = directory.join(name);
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        private_file(&file)?;
        write_header(&mut file, 0)?;
        files.push(file);
    }
    Ok([files.remove(0), files.remove(0), files.remove(0)])
}

fn repair_prefix(directory: &Path) -> io::Result<u64> {
    let mut files = Vec::with_capacity(3);
    for name in WAVS {
        let path = directory.join(name);
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(invalid("invalid WAV file"));
        }
        files.push(OpenOptions::new().read(true).write(true).open(path)?);
    }
    let frames = common_frames(&files)?;
    for file in &mut files {
        repair_open_wav(file, frames)?;
    }
    Ok(frames)
}

fn common_frames(files: &[File]) -> io::Result<u64> {
    let mut frames = u64::MAX;
    for file in files {
        let length = file.metadata()?.len();
        frames = frames.min(length.saturating_sub(HEADER_LEN) / 2);
    }
    Ok(if frames == u64::MAX {
        0
    } else {
        frames.min(MAX_DATA_BYTES / 2)
    })
}

fn repair_open_wav(file: &mut File, frames: u64) -> io::Result<()> {
    let data_bytes = frames
        .checked_mul(2)
        .ok_or_else(|| invalid("WAV too large"))?;
    file.set_len(HEADER_LEN + data_bytes)?;
    file.seek(SeekFrom::Start(0))?;
    write_header(file, data_bytes)?;
    file.flush()
}

fn write_header(file: &mut File, data_bytes: u64) -> io::Result<()> {
    let riff_size = 36u64
        .checked_add(data_bytes)
        .filter(|value| *value <= u32::MAX as u64)
        .ok_or_else(|| invalid("WAV too large"))? as u32;
    let data = u32::try_from(data_bytes).map_err(|_| invalid("WAV too large"))?;
    let mut header = [0u8; HEADER_LEN as usize];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&riff_size.to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes());
    header[22..24].copy_from_slice(&1u16.to_le_bytes());
    header[24..28].copy_from_slice(&RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(RATE * 2).to_le_bytes());
    header[32..34].copy_from_slice(&2u16.to_le_bytes());
    header[34..36].copy_from_slice(&16u16.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data.to_le_bytes());
    file.write_all(&header)
}

fn valid_wavs(directory: &Path) -> io::Result<bool> {
    for name in WAVS {
        let metadata = match fs::symlink_metadata(directory.join(name)) {
            Ok(value) => value,
            Err(_) => return Ok(false),
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() < HEADER_LEN {
            return Ok(false);
        }
    }
    Ok(true)
}

fn complete_prefix_frames(directory: &Path) -> io::Result<u64> {
    let mut frames = u64::MAX;
    for name in WAVS {
        let metadata = fs::symlink_metadata(directory.join(name))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() < HEADER_LEN {
            return Err(invalid("invalid WAV file"));
        }
        frames = frames.min((metadata.len() - HEADER_LEN) / 2);
    }
    Ok(frames.min(MAX_DATA_BYTES / 2))
}

fn clear_transcription_work(directory: &Path) -> io::Result<()> {
    let work = directory.join(TRANSCRIPTION_WORK);
    match fs::symlink_metadata(&work) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(invalid("invalid transcription work directory"))
        }
        Ok(_) => fs::remove_dir_all(work),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// A crash leaves the job lock file behind but releases its advisory lock. Only then may startup
/// or deletion remove private scratch data. A live worker in another app instance is left alone.
fn cleanup_stale_transcription_work(directory: &Path) -> io::Result<()> {
    let work = directory.join(TRANSCRIPTION_WORK);
    if !work.exists() {
        return Ok(());
    }
    let lock_path = directory.join(TRANSCRIPT_JOB_LOCK);
    let lock = match OpenOptions::new().read(true).write(true).open(lock_path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return clear_transcription_work(directory);
        }
        Err(error) => return Err(error),
    };
    match lock.try_lock() {
        Ok(()) => clear_transcription_work(directory),
        Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "transcription job is still running",
        )),
        Err(error) => Err(error.into()),
    }
}

/// Deletion never unlinks a meeting entry while another application instance owns its notes
/// lock. The caller can retry after that worker publishes a terminal result or is cancelled.
fn open_notes_lock(directory: &Path, create: bool) -> io::Result<File> {
    let path = directory.join(NOTES_JOB_LOCK);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .truncate(false)
        .create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("invalid notes job lock"));
    }
    private_file(&file)?;
    Ok(file)
}

fn clear_stale_notes_temp(directory: &Path) -> io::Result<()> {
    let path = directory.join(".notes.json.tmp");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(invalid("invalid notes temporary file"))
        }
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn validate_segments(directory: &Path, segments: &[Segment]) -> io::Result<()> {
    let summary: MeetingSummary = read_json(&directory.join(SUMMARY))?;
    for segment in segments {
        let selected = match segment.source {
            super::transcription::Source::You => summary.you,
            super::transcription::Source::Remote => summary.remote,
        };
        if !selected || segment.start_ms >= segment.end_ms || segment.end_ms > summary.duration_ms {
            return Err(invalid("invalid transcript segment timing"));
        }
    }
    Ok(())
}

fn validate_note_items(directory: &Path, items: &[NoteItem]) -> io::Result<()> {
    let summary: MeetingSummary = read_json(&directory.join(SUMMARY))?;
    for item in items {
        let selected = match item.source {
            super::transcription::Source::You => summary.you,
            super::transcription::Source::Remote => summary.remote,
        };
        if !selected || item.start_ms >= item.end_ms || item.end_ms > summary.duration_ms {
            return Err(invalid("invalid notes item timing"));
        }
    }
    Ok(())
}

fn remove_entry_contents(directory: &Path) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if ty.is_symlink()
            || !ty.is_file()
            || !matches!(
                name.as_ref(),
                "you.wav"
                    | "remote.wav"
                    | "playback.wav"
                    | SUMMARY
                    | TRANSCRIPT
                    | TRANSCRIPT_STATE
                    | TRANSCRIPT_JOB_LOCK
                    | NOTES
                    | NOTES_JOB_LOCK
                    | ".notes.json.tmp"
            )
        {
            return Err(invalid("refusing unsafe meeting entry"));
        }
        fs::remove_file(entry.path())?;
    }
    Ok(())
}

fn write_json_private<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("missing parent"))?;
    let temporary = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("invalid name"))?
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| {
        private_file(&file)?;
        serde_json::to_writer(&mut file, value).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn read_json<T: for<'a> Deserialize<'a>>(path: &Path) -> io::Result<T> {
    let file = File::open(path)?;
    serde_json::from_reader(file).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Opens a regular library sidecar without following a final symlink, checks its serialized
/// size, then caps the actual reader too so a concurrent writer cannot expand it past the bound.
fn read_json_bounded<T: for<'a> Deserialize<'a>>(path: &Path, max_bytes: u64) -> io::Result<T> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid("transcript is not a regular library file"));
    }
    if metadata.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            "transcript sidecar exceeds ask read limit",
        ));
    }
    serde_json::from_reader(BufReader::new(file.take(max_bytes.saturating_add(1))))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn symlink_or_missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_symlink() || !metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 35
        && bytes.starts_with(b"m-")
        && bytes[18] == b'-'
        && bytes.iter().enumerate().all(|(index, byte)| {
            index == 0 || index == 1 || index == 18 || byte.is_ascii_hexdigit()
        })
}

fn now_ms() -> io::Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis() as u64)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn lock_error<T>(_error: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("meeting store lock poisoned")
}

#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}
#[cfg(not(unix))]
fn private_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}
#[cfg(unix)]
fn private_file(file: &File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}
#[cfg(not(unix))]
fn private_file(_file: &File) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gaps() -> Vec<MeetingGap> {
        Vec::new()
    }

    fn finalized(store: &Store) -> String {
        let mut writer = store.begin([true, false]).expect("begin meeting");
        let id = writer.id().to_owned();
        writer.append(&vec![[0, 0]; 48_000]).expect("seed audio");
        writer.finish(gaps(), 0, false).expect("finalize meeting");
        id
    }

    fn ready_notes() -> StoredNotes {
        StoredNotes {
            summary: vec![NoteItem {
                text: "Launch agreed".to_owned(),
                segment_index: 0,
                source: super::super::transcription::Source::You,
                start_ms: 10,
                end_ms: 20,
                owner: None,
                due_date: None,
            }],
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: None,
        }
    }

    #[test]
    fn writes_synchronized_pcm_wavs_and_single_source_mix() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        let mut writer = store.begin([true, false]).unwrap();
        let id = writer.id().to_owned();
        writer.append(&[[1000, 3000], [-1000, 3000]]).unwrap();
        writer.finish(gaps(), 0, false).unwrap();
        let playback = fs::read(store.playback_path(&id).unwrap()).unwrap();
        assert_eq!(&playback[..4], b"RIFF");
        assert_eq!(&playback[8..12], b"WAVE");
        assert_eq!(&playback[44..48], &[0xe8, 3, 0x18, 0xfc]);
        assert_eq!(
            fs::metadata(temp.path().join("meetings").join(id).join("you.wav"))
                .unwrap()
                .len(),
            48
        );
    }

    #[test]
    fn recover_repairs_partial_writes_as_interrupted() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        let writer = store.begin([true, true]).unwrap();
        let id = writer.id().to_owned();
        drop(writer);
        let path = temp.path().join("meetings").join(&id).join("remote.wav");
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(&[1]).unwrap();
        store.recover().unwrap();
        let summary = store.list().unwrap().pop().unwrap();
        assert!(summary.incomplete);
        assert_eq!(summary.duration_ms, 0);
        assert!(store.playback_path(&id).is_ok());
    }

    #[test]
    fn second_store_does_not_recover_a_live_writer() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("meetings");
        let first = Store::new(root.clone());
        let writer = first.begin([true, true]).unwrap();
        let second = Store::new(root);
        second.recover().unwrap();
        assert!(second.list().unwrap().is_empty());
        drop(writer);
        second.recover().unwrap();
        assert_eq!(second.list().unwrap().len(), 1);
    }

    #[test]
    fn reserved_manifest_keeps_prefix_visible_when_final_write_fails() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        let mut writer = store.begin([true, true]).unwrap();
        let id = writer.id().to_owned();
        writer.append(&vec![[100, -100]; 96_000]).unwrap();
        store.fail_next_summary();
        let summary = writer.finish(gaps(), 0, false).unwrap();
        assert!(summary.incomplete);
        let reopened = Store::new(temp.path().join("meetings"));
        let recovered = reopened.list().unwrap().pop().unwrap();
        assert!(recovered.incomplete);
        assert_eq!(recovered.duration_ms, 2_000);
        assert!(reopened.playback_path(&id).is_ok());
    }

    #[test]
    fn rejects_path_ids_and_symlink_entries() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        assert!(store.delete("../anything").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path(), temp.path().join("meetings-link")).unwrap();
            let unsafe_store = Store::new(temp.path().join("meetings-link"));
            assert!(unsafe_store.list().is_err());
        }
    }

    #[test]
    fn creates_a_fresh_nested_private_profile_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("fresh").join("profile").join("meetings");
        let store = Store::new(root.clone());
        let writer = store.begin([true, false]).unwrap();
        drop(writer);
        assert!(root.is_dir());
        assert!(root.parent().unwrap().is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&root).unwrap().permissions().mode() & 0o077, 0);
            assert_eq!(
                fs::metadata(root.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }

    #[test]
    fn transcript_marker_is_small_and_legacy_entries_default_to_not_started() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        let writer = store.begin([true, false]).unwrap();
        let id = writer.id().to_owned();
        writer.finish(gaps(), 0, false).unwrap();
        assert_eq!(
            store.list().unwrap()[0].transcript_state,
            TranscriptState::NotStarted
        );

        store
            .write_transcript(
                &id,
                &StoredTranscript {
                    segments: Vec::new(),
                    error: Some(TranscriptFailure::Interrupted),
                },
            )
            .unwrap();
        assert_eq!(
            store.list().unwrap()[0].transcript_state,
            TranscriptState::Failed
        );
        assert!(
            temp.path()
                .join("meetings")
                .join(&id)
                .join(TRANSCRIPT_STATE)
                .metadata()
                .unwrap()
                .len()
                < 128
        );
    }

    #[test]
    fn notes_are_private_and_a_late_publish_after_delete_cannot_resurrect_them() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let id = finalized(&store);
        store.write_notes(&id, &ready_notes()).expect("write notes");
        assert_eq!(
            store
                .notes(&id)
                .expect("read notes")
                .expect("notes")
                .summary[0]
                .text,
            "Launch agreed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(root.join(&id)).unwrap().permissions().mode() & 0o077,
                0
            );
            assert_eq!(
                fs::metadata(root.join(&id).join(NOTES))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
        store.delete(&id).expect("delete entry");
        assert!(store.write_notes(&id, &ready_notes()).is_err());
        assert!(store.notes(&id).is_err());
        assert!(!root.join(id).exists());
    }

    #[test]
    fn notes_claim_is_cross_instance_and_blocks_delete_until_released() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let first = Store::new(root.clone());
        let id = finalized(&first);
        let claim = first.claim_notes(&id).expect("claim notes").expect("claim");
        let second = Store::new(root);
        assert!(second.claim_notes(&id).expect("competing claim").is_none());
        assert_eq!(
            second
                .delete(&id)
                .expect_err("active notes prevent delete")
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(claim);
        second.delete(&id).expect("delete after release");
        assert!(first.write_notes(&id, &ready_notes()).is_err());
    }

    #[test]
    fn notes_lock_symlink_is_rejected_without_following_it() {
        let temp = tempfile::tempdir().expect("private store");
        let store = Store::new(temp.path().join("meetings"));
        let id = finalized(&store);
        #[cfg(unix)]
        {
            let target = temp.path().join("outside-lock");
            fs::write(&target, b"unchanged").expect("outside file");
            std::os::unix::fs::symlink(
                &target,
                temp.path().join("meetings").join(&id).join(NOTES_JOB_LOCK),
            )
            .expect("unsafe symlink");
            assert!(store.claim_notes(&id).is_err());
            assert!(store.notes_active_elsewhere(&id).is_err());
            assert_eq!(fs::read(target).expect("outside remains"), b"unchanged");
        }
    }

    #[test]
    fn deleting_missing_or_already_deleted_meeting_is_safe() {
        let temp = tempfile::tempdir().expect("private store");
        let store = Store::new(temp.path().join("meetings"));
        let id = finalized(&store);
        store.delete(&id).expect("first delete");
        assert!(store.delete(&id).is_err());
    }

    #[test]
    fn stale_notes_temp_is_reclaimed_for_retry_and_delete() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let id = finalized(&store);
        let temporary = root.join(&id).join(".notes.json.tmp");
        fs::write(&temporary, b"crash residue").expect("write residue");
        store
            .write_notes(&id, &ready_notes())
            .expect("retry notes write");
        assert!(!temporary.exists(), "retry removes stale temp");
        fs::write(&temporary, b"crash residue").expect("write residue");
        store.delete(&id).expect("delete with residue");
        assert!(!root.join(id).exists());
    }

    #[test]
    fn corrupted_persisted_note_sidecar_is_rejected_before_playback_metadata_is_exposed() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let id = finalized(&store);
        let corrupt = StoredNotes {
            summary: vec![NoteItem {
                text: "bad timing".to_owned(),
                segment_index: 0,
                source: super::super::transcription::Source::Remote,
                start_ms: 999,
                end_ms: 1_001,
                owner: None,
                due_date: None,
            }],
            decisions: Vec::new(),
            action_items: Vec::new(),
            error: None,
        };
        fs::write(
            root.join(&id).join(NOTES),
            serde_json::to_vec(&corrupt).expect("serialize corrupt sidecar"),
        )
        .expect("inject corrupt sidecar");
        assert!(store.notes(&id).is_err());
    }

    #[test]
    fn valid_legacy_recovered_duration_accepts_bounded_saved_transcript() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let mut writer = store.begin([true, false]).expect("begin meeting");
        let id = writer.id().to_owned();
        writer.append(&vec![[0, 0]; 48_000]).expect("seed audio");
        drop(writer);
        let reopened = Store::new(root);
        reopened.recover().expect("recover legacy entry");
        reopened
            .write_transcript(
                &id,
                &StoredTranscript {
                    segments: vec![Segment {
                        source: super::super::transcription::Source::You,
                        start_ms: 0,
                        end_ms: 1_000,
                        text: "bounded legacy segment".to_owned(),
                    }],
                    error: None,
                },
            )
            .expect("write legacy transcript");
        assert_eq!(
            reopened
                .notes_input(&id)
                .expect("bounded legacy input")
                .len(),
            1
        );
        assert_eq!(
            reopened.ask_input(&id).expect("bounded ask input").len(),
            1,
            "Ask accepts a normal validated saved transcript"
        );
    }

    #[test]
    fn ask_rejects_an_oversized_serialized_transcript_before_deserializing_it() {
        let temp = tempfile::tempdir().expect("private store");
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let id = finalized(&store);
        let oversized = StoredTranscript {
            segments: vec![Segment {
                source: super::super::transcription::Source::You,
                start_ms: 0,
                end_ms: 1_000,
                text: "x".repeat(MAX_ASK_TRANSCRIPT_JSON_BYTES as usize),
            }],
            error: None,
        };
        let serialized = serde_json::to_vec(&oversized).expect("serialize oversized transcript");
        assert!(serialized.len() as u64 > MAX_ASK_TRANSCRIPT_JSON_BYTES);
        fs::write(root.join(&id).join(TRANSCRIPT), serialized).expect("inject transcript");

        assert_eq!(
            store.ask_input(&id),
            Err(NotesError::TranscriptTooLarge),
            "the bounded Ask path must reject before serde reads the large text"
        );
    }

    #[test]
    fn delete_removes_transcript_artifacts_and_a_late_publish_cannot_resurrect_entry() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("meetings"));
        let writer = store.begin([true, false]).unwrap();
        let id = writer.id().to_owned();
        writer.finish(gaps(), 0, false).unwrap();
        store.delete(&id).unwrap();
        assert!(
            store
                .write_transcript(
                    &id,
                    &StoredTranscript {
                        segments: Vec::new(),
                        error: None,
                    },
                )
                .is_err()
        );
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn separate_stores_cannot_claim_the_same_transcription_job() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("meetings");
        let first = Store::new(root.clone());
        let writer = first.begin([true, false]).unwrap();
        let id = writer.id().to_owned();
        writer.finish(gaps(), 0, false).unwrap();
        let claim = first
            .claim_transcription(&id)
            .unwrap()
            .expect("first claim");
        let second = Store::new(root);
        assert!(second.claim_transcription(&id).unwrap().is_none());
        drop(claim);
        assert!(second.claim_transcription(&id).unwrap().is_some());
    }

    #[test]
    fn recovery_and_delete_reclaim_fixed_private_transcription_work() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("meetings");
        let store = Store::new(root.clone());
        let writer = store.begin([true, false]).unwrap();
        let id = writer.id().to_owned();
        writer.finish(gaps(), 0, false).unwrap();
        let work = root.join(&id).join(TRANSCRIPTION_WORK);
        fs::create_dir(&work).unwrap();
        fs::write(work.join("private-chunk.wav"), b"derivative").unwrap();

        Store::new(root.clone()).recover().unwrap();
        assert!(!work.exists(), "stale crash scratch is removed on reopen");

        let work = Store::new(root.clone())
            .prepare_transcription_work(&id)
            .unwrap();
        fs::write(work.join("private-output.json"), b"derivative").unwrap();
        store.delete(&id).unwrap();
        assert!(
            !root.join(id).exists(),
            "delete removes all private derivatives"
        );
    }
}
