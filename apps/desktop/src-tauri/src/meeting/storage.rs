//! Private, crash-recoverable on-disk storage for local meeting recordings.
//!
//! A session directory is deliberately a small, fixed-format library entry.  In
//! particular, callers can never turn an ID into an arbitrary path.

use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use audio_engine::MeetingGap;
use serde::{Deserialize, Serialize};

const HEADER_LEN: u64 = 44;
const RATE: u32 = 48_000;
const MAX_DATA_BYTES: u64 = u32::MAX as u64 - 36;
const WAVS: [&str; 3] = ["you.wav", "remote.wav", "playback.wav"];
const ACTIVE: &str = "active.json";
const ACTIVE_LOCK: &str = ".active.lock";
const SUMMARY: &str = "summary.json";
const SUMMARY_RESERVE: &str = ".summary.reserve";
const WRITE_CHUNK_FRAMES: usize = 4096;

#[derive(Clone)]
pub(crate) struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    root: PathBuf,
    active: Mutex<HashSet<String>>,
    #[cfg(test)]
    fail_next_summary: std::sync::atomic::AtomicBool,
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
                result.push(summary);
            }
        }
        result.sort_by_key(|summary| std::cmp::Reverse(summary.started_at_ms));
        Ok(result)
    }

    pub(crate) fn delete(&self, id: &str) -> io::Result<()> {
        let directory = self.finalized_directory(id)?;
        remove_entry_contents(&directory)?;
        fs::remove_dir(directory)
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
                "you.wav" | "remote.wav" | "playback.wav" | SUMMARY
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
}
