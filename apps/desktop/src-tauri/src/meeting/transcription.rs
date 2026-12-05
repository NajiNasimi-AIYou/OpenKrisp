//! Bounded, local whisper.cpp transcription for finalized meeting WAVs.
//!
//! The recorder writes mono 48 kHz PCM WAVs.  This module never modifies those
//! recordings: it streams them into short-lived private 16 kHz WAV chunks for
//! whisper.cpp, then removes the directory on every normal/cancelled exit.

use std::{
    env,
    fs::{self, File},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

use serde::{Deserialize, Serialize};

const INPUT_RATE: u32 = 48_000;
const OUTPUT_RATE: u32 = 16_000;
const BYTES_PER_INPUT_FRAME: u64 = 2;
const MAX_CHUNK_MS: u64 = 29_000;
const SILENCE_PAD_SAMPLES: u64 = OUTPUT_RATE as u64 / 50;
const SILENCE_CUT_SAMPLES: usize = OUTPUT_RATE as usize / 100;
const CHILD_POLL: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Source {
    You,
    Remote,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Segment {
    pub(crate) source: Source,
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) text: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Failure {
    CliMissing,
    ModelMissing,
    ProcessingFailed,
    Interrupted,
}

/// Transcribe independent captured tracks.  The returned list is deterministic:
/// chronological by timestamp, then `You` before `Remote` for an exact tie.
pub(crate) fn transcribe(
    tracks: &[(Source, PathBuf)],
    duration_ms: u64,
    model_dir: &Path,
    work_dir: &Path,
    cancelled: &AtomicBool,
) -> Result<Vec<Segment>, Failure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(Failure::Interrupted);
    }
    let cli = resolve_cli().ok_or(Failure::CliMissing)?;
    let model = resolve_model(model_dir).ok_or(Failure::ModelMissing)?;
    let temporary = tempfile::Builder::new()
        .prefix("openkrisp-whisper-")
        .tempdir_in(work_dir)
        .map_err(|_| Failure::ProcessingFailed)?;
    private_dir(temporary.path()).map_err(|_| Failure::ProcessingFailed)?;

    let mut all = Vec::new();
    for (index, (source, path)) in tracks.iter().enumerate() {
        if cancelled.load(Ordering::Acquire) {
            return Err(Failure::Interrupted);
        }
        all.extend(transcribe_track(
            &cli,
            &model,
            *source,
            path,
            temporary.path(),
            index,
            duration_ms,
            cancelled,
        )?);
    }
    all.sort_by_key(|segment| {
        (
            segment.start_ms,
            segment.end_ms,
            match segment.source {
                Source::You => 0_u8,
                Source::Remote => 1_u8,
            },
            segment.text.clone(),
        )
    });
    Ok(all)
}

struct Chunk {
    path: PathBuf,
    offset_ms: u64,
    duration_ms: u64,
}

#[allow(clippy::too_many_arguments)] // The explicit dependencies keep this native worker stateless.
fn transcribe_track(
    cli: &Path,
    model: &Path,
    source: Source,
    source_path: &Path,
    temp: &Path,
    track: usize,
    duration_ms: u64,
    cancelled: &AtomicBool,
) -> Result<Vec<Segment>, Failure> {
    let mut reader = WavReader::open(source_path).map_err(|_| Failure::ProcessingFailed)?;
    let mut results = Vec::new();
    let mut consumed = 0_u64;
    let max_samples = MAX_CHUNK_MS * OUTPUT_RATE as u64 / 1_000;
    let mut part = 0_usize;
    while let Some(mut samples) = reader.next_window(max_samples as usize, cancelled)? {
        if cancelled.load(Ordering::Acquire) {
            return Err(Failure::Interrupted);
        }
        // Prefer a near-zero cut in the final second. The retained tail is bounded to that
        // second and keeps an utterance from being split at an arbitrary sample.
        if samples.len() == max_samples as usize
            && let Some(cut) = silence_aligned_cut(&samples)
            && cut > 0
            && cut < samples.len()
        {
            reader.put_back(samples.split_off(cut));
        }
        let window_samples = samples.len() as u64;
        if let Some((speech_start, speech_end)) = speech_span(&samples) {
            let path = temp.join(format!("{track}-{part}.wav"));
            write_wav_16k(&path, &samples[speech_start as usize..speech_end as usize])
                .map_err(|_| Failure::ProcessingFailed)?;
            let chunk = Chunk {
                path,
                offset_ms: consumed.saturating_add(speech_start).saturating_mul(1_000)
                    / OUTPUT_RATE as u64,
                duration_ms: (speech_end - speech_start).saturating_mul(1_000) / OUTPUT_RATE as u64,
            };
            if chunk.offset_ms < duration_ms {
                let transcription = run_chunk(cli, model, source, &chunk, duration_ms, cancelled);
                // Delete each private derivative before moving to the next bounded window.
                let _ = fs::remove_file(&chunk.path);
                let output = chunk.path.with_extension("out");
                let _ = fs::remove_file(format!("{}.json", output.display()));
                let _ = fs::remove_file(output);
                results.extend(transcription?);
            }
            part += 1;
        }
        consumed = consumed.saturating_add(window_samples);
    }
    Ok(results)
}

fn speech_span(samples: &[i16]) -> Option<(u64, u64)> {
    let first = samples
        .iter()
        .position(|sample| !digital_silence(*sample))? as u64;
    let last = samples
        .iter()
        .rposition(|sample| !digital_silence(*sample))? as u64
        + 1;
    Some((
        first.saturating_sub(SILENCE_PAD_SAMPLES),
        (last + SILENCE_PAD_SAMPLES).min(samples.len() as u64),
    ))
}

fn digital_silence(sample: i16) -> bool {
    sample.unsigned_abs() <= 4
}

fn silence_aligned_cut(samples: &[i16]) -> Option<usize> {
    let min = samples.len().saturating_sub(OUTPUT_RATE as usize);
    (min..samples.len().saturating_sub(SILENCE_CUT_SAMPLES))
        .rev()
        .find(|&index| {
            samples[index..index + SILENCE_CUT_SAMPLES]
                .iter()
                .all(|&sample| digital_silence(sample))
        })
}

fn run_chunk(
    cli: &Path,
    model: &Path,
    source: Source,
    chunk: &Chunk,
    duration_ms: u64,
    cancelled: &AtomicBool,
) -> Result<Vec<Segment>, Failure> {
    let output = chunk.path.with_extension("out");
    let json = PathBuf::from(format!("{}.json", output.display()));
    let mut child = Command::new(cli)
        .arg("--model")
        .arg(model)
        .arg("--file")
        .arg(&chunk.path)
        .arg("--output-json")
        .arg("--output-file")
        .arg(&output)
        .arg("--no-prints")
        .arg("--no-gpu")
        .arg("--language")
        .arg("auto")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Failure::ProcessingFailed)?;
    wait_child(&mut child, cancelled)?;
    let data = fs::read(json).map_err(|_| Failure::ProcessingFailed)?;
    if data.len() > 2 * 1024 * 1024 {
        return Err(Failure::ProcessingFailed);
    }
    let parsed: WhisperJson =
        serde_json::from_slice(&data).map_err(|_| Failure::ProcessingFailed)?;
    let limit = duration_ms.min(chunk.offset_ms.saturating_add(chunk.duration_ms));
    Ok(parsed
        .transcription
        .into_iter()
        .filter_map(|entry| {
            let text = entry.text.trim().to_owned();
            let offsets = entry.offsets?;
            if text.is_empty() || offsets.from > offsets.to {
                return None;
            }
            let start_ms = chunk.offset_ms.saturating_add(offsets.from).min(limit);
            let end_ms = chunk.offset_ms.saturating_add(offsets.to).min(limit);
            (end_ms > start_ms).then_some(Segment {
                source,
                start_ms,
                end_ms,
                text,
            })
        })
        .collect())
}

fn wait_child(child: &mut Child, cancelled: &AtomicBool) -> Result<(), Failure> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            terminate(child);
            return Err(Failure::Interrupted);
        }
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err(Failure::ProcessingFailed),
            Err(_) => {
                terminate(child);
                return Err(Failure::ProcessingFailed);
            }
            Ok(None) => thread::sleep(CHILD_POLL),
        }
    }
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn resolve_cli() -> Option<PathBuf> {
    env::var_os("OPENKRISP_WHISPER_CLI")
        .map(PathBuf::from)
        .filter(|path| trusted_executable(path))
        .or_else(|| {
            [
                "/opt/homebrew/bin/whisper-cli",
                "/usr/local/bin/whisper-cli",
                "/usr/bin/whisper-cli",
            ]
            .iter()
            .map(PathBuf::from)
            .find(|path| trusted_executable(path))
        })
}

fn resolve_model(model_dir: &Path) -> Option<PathBuf> {
    env::var_os("OPENKRISP_WHISPER_MODEL")
        .map(PathBuf::from)
        .filter(|path| trusted_file(path))
        .or_else(|| {
            let path = model_dir.join("ggml-base.bin");
            trusted_file(&path).then_some(path)
        })
}

fn trusted_file(path: &Path) -> bool {
    path.is_absolute() && path.metadata().is_ok_and(|metadata| metadata.is_file())
}

fn trusted_executable(path: &Path) -> bool {
    trusted_file(path)
}

fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

struct WavReader {
    reader: BufReader<File>,
    bytes: u64,
    pending: Vec<i16>,
    raw: Vec<i16>,
    raw_at: usize,
    #[cfg(test)]
    block_reads: usize,
}

impl WavReader {
    fn open(path: &Path) -> io::Result<Self> {
        let mut reader = BufReader::new(File::open(path)?);
        let mut header = [0_u8; 12];
        reader.read_exact(&mut header)?;
        if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a WAV"));
        }
        let mut format = None;
        let mut data = None;
        loop {
            let mut chunk = [0_u8; 8];
            if reader.read_exact(&mut chunk).is_err() {
                break;
            }
            let length = u32::from_le_bytes(chunk[4..].try_into().expect("chunk length")) as u64;
            match &chunk[..4] {
                b"fmt " if length >= 16 => {
                    let mut value = [0_u8; 16];
                    reader.read_exact(&mut value)?;
                    format = Some((
                        u16::from_le_bytes(value[0..2].try_into().expect("format")),
                        u16::from_le_bytes(value[2..4].try_into().expect("channels")),
                        u32::from_le_bytes(value[4..8].try_into().expect("rate")),
                        u16::from_le_bytes(value[14..16].try_into().expect("bits")),
                    ));
                    reader.seek(SeekFrom::Current((length - 16 + length % 2) as i64))?;
                }
                b"data" => {
                    data = Some((reader.stream_position()?, length));
                    break;
                }
                _ => {
                    reader.seek(SeekFrom::Current((length + length % 2) as i64))?;
                }
            }
        }
        if format != Some((1, 1, INPUT_RATE, 16)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected 48 kHz mono PCM16",
            ));
        }
        let (offset, bytes) =
            data.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing data"))?;
        if bytes % BYTES_PER_INPUT_FRAME != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "partial PCM frame",
            ));
        }
        reader.seek(SeekFrom::Start(offset))?;
        Ok(Self {
            reader,
            bytes,
            pending: Vec::new(),
            raw: Vec::new(),
            raw_at: 0,
            #[cfg(test)]
            block_reads: 0,
        })
    }

    fn put_back(&mut self, mut samples: Vec<i16>) {
        samples.append(&mut self.pending);
        self.pending = samples;
    }

    fn next_window(
        &mut self,
        maximum: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<Vec<i16>>, Failure> {
        let mut samples = std::mem::take(&mut self.pending);
        if samples.len() >= maximum {
            let tail = samples.split_off(maximum);
            self.put_back(tail);
            return Ok(Some(samples));
        }
        while samples.len() < maximum {
            if cancelled.load(Ordering::Acquire) {
                return Err(Failure::Interrupted);
            }
            let Some(first) = self.next_input_sample()? else {
                break;
            };
            let Some(second) = self.next_input_sample()? else {
                break;
            };
            let Some(third) = self.next_input_sample()? else {
                break;
            };
            // Averaging each 3-frame group provides a compact anti-aliasing filter while
            // retaining exact 48 kHz -> 16 kHz phase across OS reads and output windows.
            let average = (i32::from(first) + i32::from(second) + i32::from(third)) / 3;
            samples.push(average as i16);
        }
        Ok((!samples.is_empty()).then_some(samples))
    }

    fn next_input_sample(&mut self) -> Result<Option<i16>, Failure> {
        if self.raw_at == self.raw.len() {
            if self.bytes == 0 {
                return Ok(None);
            }
            const READ_BYTES: usize = 16 * 1024;
            let wanted = usize::try_from(self.bytes.min(READ_BYTES as u64))
                .map_err(|_| Failure::ProcessingFailed)?;
            let mut buffer = [0_u8; READ_BYTES];
            self.reader
                .read_exact(&mut buffer[..wanted])
                .map_err(|_| Failure::ProcessingFailed)?;
            self.bytes -= wanted as u64;
            self.raw.clear();
            let (pairs, remainder) = buffer[..wanted].as_chunks::<2>();
            debug_assert!(remainder.is_empty(), "WAV data has complete PCM16 frames");
            self.raw
                .extend(pairs.iter().map(|pair| i16::from_le_bytes(*pair)));
            self.raw_at = 0;
            #[cfg(test)]
            {
                self.block_reads += 1;
            }
        }
        let sample = self.raw[self.raw_at];
        self.raw_at += 1;
        Ok(Some(sample))
    }

    #[cfg(test)]
    fn block_read_count(&self) -> usize {
        self.block_reads
    }
}

fn write_wav_16k(path: &Path, samples: &[i16]) -> io::Result<()> {
    let bytes = u32::try_from(samples.len().saturating_mul(2))
        .map_err(|_| io::Error::other("WAV too large"))?;
    let mut output = File::create(path)?;
    output.write_all(b"RIFF")?;
    output.write_all(
        &(36_u32
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("WAV too large"))?)
        .to_le_bytes(),
    )?;
    output.write_all(b"WAVEfmt ")?;
    output.write_all(&16_u32.to_le_bytes())?;
    output.write_all(&1_u16.to_le_bytes())?;
    output.write_all(&1_u16.to_le_bytes())?;
    output.write_all(&OUTPUT_RATE.to_le_bytes())?;
    output.write_all(&(OUTPUT_RATE * 2).to_le_bytes())?;
    output.write_all(&2_u16.to_le_bytes())?;
    output.write_all(&16_u16.to_le_bytes())?;
    output.write_all(b"data")?;
    output.write_all(&bytes.to_le_bytes())?;
    for sample in samples {
        output.write_all(&sample.to_le_bytes())?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct WhisperJson {
    transcription: Vec<WhisperEntry>,
}
#[derive(Deserialize)]
struct WhisperEntry {
    offsets: Option<Offsets>,
    text: String,
}
#[derive(Deserialize)]
struct Offsets {
    from: u64,
    to: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn silence_is_trimmed_with_a_small_timestamp_preserving_pad() {
        let mut samples = vec![0; OUTPUT_RATE as usize * 6];
        samples.extend([1000; 100]);
        samples.extend([0; 100]);
        let (start, end) = speech_span(&samples).expect("speech");
        assert_eq!(start, OUTPUT_RATE as u64 * 6 - SILENCE_PAD_SAMPLES);
        assert_eq!(end, samples.len() as u64);
    }

    #[test]
    fn rejects_relative_cli_and_model_overrides() {
        assert!(!trusted_executable(Path::new("whisper-cli")));
        assert!(!trusted_file(Path::new("model.bin")));
    }

    #[test]
    fn writes_16khz_pcm_wav() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("chunk.wav");
        write_wav_16k(&path, &[1, -2, 3]).expect("write WAV");
        assert!(
            WavReader::open(&path).is_err(),
            "a 16 kHz intermediate is not 48 kHz input"
        );
        let bytes = fs::read(path).expect("read WAV");
        assert_eq!(&bytes[24..28], &OUTPUT_RATE.to_le_bytes());
    }

    #[test]
    fn padded_eof_and_long_digital_silence_make_forward_progress() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let path = temporary.path().join("quiet.wav");
        let max = (MAX_CHUNK_MS * INPUT_RATE as u64 / 1_000) as usize;
        write_input_wav(&path, &vec![0; max * 2 + 1]).expect("write input WAV");
        let cancelled = AtomicBool::new(false);
        let mut reader = WavReader::open(&path).expect("open input WAV");
        let mut windows = 0;
        while let Some(mut samples) = reader
            .next_window(
                (MAX_CHUNK_MS * OUTPUT_RATE as u64 / 1_000) as usize,
                &cancelled,
            )
            .expect("read window")
        {
            if samples.len() == (MAX_CHUNK_MS * OUTPUT_RATE as u64 / 1_000) as usize
                && let Some(cut) = silence_aligned_cut(&samples)
                && cut > 0
                && cut < samples.len()
            {
                reader.put_back(samples.split_off(cut));
            }
            windows += 1;
            assert!(windows < 5, "a zero tail must not be put back forever");
        }
        assert!(
            windows >= 2,
            "the long silent input must be consumed in bounded windows"
        );
        assert!(
            reader.block_read_count() < 1_000,
            "PCM must be read in blocks, not per sample"
        );
    }

    fn write_input_wav(path: &Path, samples: &[i16]) -> io::Result<()> {
        let bytes = u32::try_from(samples.len().saturating_mul(2))
            .map_err(|_| io::Error::other("WAV too large"))?;
        let mut output = File::create(path)?;
        output.write_all(b"RIFF")?;
        output.write_all(&(36 + bytes).to_le_bytes())?;
        output.write_all(b"WAVEfmt ")?;
        output.write_all(&16_u32.to_le_bytes())?;
        output.write_all(&1_u16.to_le_bytes())?;
        output.write_all(&1_u16.to_le_bytes())?;
        output.write_all(&INPUT_RATE.to_le_bytes())?;
        output.write_all(&(INPUT_RATE * 2).to_le_bytes())?;
        output.write_all(&2_u16.to_le_bytes())?;
        output.write_all(&16_u16.to_le_bytes())?;
        output.write_all(b"data")?;
        output.write_all(&bytes.to_le_bytes())?;
        for sample in samples {
            output.write_all(&sample.to_le_bytes())?;
        }
        Ok(())
    }

    /// Real-engine regression (never part of ordinary CI). Set
    /// `OPENKRISP_TRANSCRIPTION_SMOKE_DIR` to a private fixture directory containing
    /// `remote.wav` (six seconds of leading digital silence followed by speech) and the
    /// normal `ggml-base.bin` model, then run this ignored test explicitly.
    #[test]
    #[ignore = "requires an explicitly supplied local whisper fixture and model"]
    fn real_engine_remote_leading_silence_fixture() {
        let root = PathBuf::from(
            env::var_os("OPENKRISP_TRANSCRIPTION_SMOKE_DIR").expect("set fixture directory"),
        );
        let work = tempfile::tempdir().expect("temporary work directory");
        let cancelled = AtomicBool::new(false);
        let result = transcribe(
            &[(Source::Remote, root.join("remote.wav"))],
            12_000,
            &root,
            work.path(),
            &cancelled,
        )
        .expect("whisper smoke");
        assert!(!result.is_empty(), "fixture must produce text");
        assert!(
            result[0].start_ms >= 5_900,
            "leading silence must remain in the timeline"
        );
    }
}
