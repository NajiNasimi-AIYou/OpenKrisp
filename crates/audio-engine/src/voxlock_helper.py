#!/usr/bin/env python3
"""Private, binary-only sherpa-onnx VoxLock helper (protocol v1)."""

import os
import queue
import struct
import sys
import threading
from contextlib import contextmanager

import numpy as np
import sherpa_onnx


FRAME = 160
SAMPLE_RATE = 16000
BATCH_FRAMES = 4
BATCH_SAMPLES = BATCH_FRAMES * FRAME
# The model emits its first samples after receiving four 10 ms frames. Its
# emitted samples are aligned to the first frame, so retain three frames of
# silence before exposing its stream.
MODEL_DELAY = 3 * FRAME
# With 256/128 model output alternation, this is substantially above the
# steady-state residual while still making an unexpected native result fatal.
MAX_FIFO = MODEL_DELAY + BATCH_SAMPLES
SPEAKER_MODEL = "wespeaker_en_voxceleb_resnet34_LM.onnx"
GATE_WINDOW = 96 * FRAME  # 960 ms of causal post-VoxLock audio.
GATE_UPDATE = 20 * FRAME  # Re-score each 200 ms.
GATE_THREADS = 2
GATE_MIDPOINT = 0.50
GATE_HYSTERESIS = 0.02
GATE_FLOOR_GAIN = 0.20  # About -14 dB while the enrolled voice is uncertain.
GATE_SMOOTHING = 0.45
GATE_RMS_FLOOR = 0.0031622776601683794  # -50 dBFS; no speech evidence below this.
GATE_STALE_SAMPLES = 5 * GATE_UPDATE  # 1 second without a completed score.
GATE_TIMEOUT_SAMPLES = 15 * GATE_UPDATE  # 3 seconds: native verifier is stuck.


def fail(message):
    # Never include exception text: the helper is launched with a private
    # reference copy and stderr can otherwise disclose its pathname.
    sys.stderr.write("voxlock: " + message + "\n")
    sys.stderr.flush()
    raise SystemExit(2)


def exact(stream, count):
    data = stream.read(count)
    if len(data) != count:
        raise EOFError
    return data


@contextmanager
def quiet_native_stderr():
    """Keep native model diagnostics from revealing the private WAV path."""
    try:
        saved = os.dup(2)
        null = os.open(os.devnull, os.O_WRONLY)
        os.dup2(null, 2)
    except OSError:
        fail("cannot protect reference privacy")
    try:
        yield
    finally:
        try:
            os.dup2(saved, 2)
        finally:
            os.close(saved)
            os.close(null)


def load_reference(path):
    """Read only canonical 16-kHz, mono, signed-PCM16 RIFF WAV.

    The data chunk's bounded size is checked from the header before it is read;
    this avoids allocating from an untrusted WAV frame count.
    """
    try:
        with open(path, "rb") as wav:
            header = exact(wav, 12)
            if header[:4] != b"RIFF" or header[8:] != b"WAVE":
                fail("reference must be 16 kHz mono PCM16 WAV")
            # Reject a file whose RIFF container declares less (or more) than
            # it contains. This also prevents chunk seeks from walking a
            # malformed trailing payload.
            file_size = os.fstat(wav.fileno()).st_size
            riff_end = struct.unpack("<I", header[4:8])[0] + 8
            if riff_end != file_size:
                fail("reference must be 16 kHz mono PCM16 WAV")

            fmt = None
            data_offset = None
            data_size = None
            while wav.tell() < riff_end:
                if riff_end - wav.tell() < 8:
                    fail("reference must be 16 kHz mono PCM16 WAV")
                chunk = exact(wav, 8)
                chunk_id, chunk_size = chunk[:4], struct.unpack("<I", chunk[4:])[0]
                chunk_end = wav.tell() + chunk_size
                padded_end = chunk_end + (chunk_size & 1)
                if chunk_end > riff_end or padded_end > riff_end:
                    fail("reference must be 16 kHz mono PCM16 WAV")
                if chunk_id == b"fmt ":
                    if fmt is not None or data_offset is not None or chunk_size != 16:
                        fail("reference must be 16 kHz mono PCM16 WAV")
                    fmt = exact(wav, chunk_size)
                elif chunk_id == b"data":
                    if fmt is None or data_offset is not None:
                        fail("reference must be 16 kHz mono PCM16 WAV")
                    data_offset, data_size = wav.tell(), chunk_size
                    # Do not allocate or scan untrusted audio before the entire
                    # canonical header has been validated.
                    if data_size < 3 * SAMPLE_RATE * 2 or data_size > 30 * SAMPLE_RATE * 2 or data_size % 2:
                        fail("reference duration must be 3-30 seconds")
                    wav.seek(data_size, os.SEEK_CUR)
                else:
                    # Standard WAV writers commonly add JUNK, LIST or bext
                    # metadata. Its declared bounds and RIFF padding have
                    # already been checked above, so skipping it is safe.
                    wav.seek(chunk_size, os.SEEK_CUR)
                wav.seek(padded_end)

            if fmt is None or data_offset is None:
                fail("reference must be 16 kHz mono PCM16 WAV")
            audio_format, channels, rate, byte_rate, block_align, bits = struct.unpack("<HHIIHH", fmt[:16])
            if (audio_format, channels, rate, byte_rate, block_align, bits) != (1, 1, SAMPLE_RATE, SAMPLE_RATE * 2, 2, 16):
                fail("reference must be 16 kHz mono PCM16 WAV")
            wav.seek(data_offset)
            samples = np.frombuffer(exact(wav, data_size), dtype="<i2")
    except (EOFError, OSError, struct.error, ValueError):
        fail("cannot decode reference")

    # int64 prevents overflow during energy calculation; there are at most
    # 480,000 samples due to the bound above.
    values = samples.astype(np.int64, copy=False)
    if not np.isfinite(values).all() or float(np.mean(values * values)) < 64.0:
        fail("reference energy is too low")
    return samples


class OutputFifo:
    """Bounded sample FIFO that preserves every native model output sample."""

    def __init__(self):
        self._samples = np.zeros(MAX_FIFO, dtype=np.float32)
        self.reset()

    def reset(self):
        self._start = 0
        self._size = MODEL_DELAY
        self._samples[:MODEL_DELAY] = 0.0

    def append(self, samples):
        count = len(samples)
        if count > MAX_FIFO - self._size:
            fail("model output buffering failed")
        end = (self._start + self._size) % MAX_FIFO
        first = min(count, MAX_FIFO - end)
        self._samples[end:end + first] = samples[:first]
        if count > first:
            self._samples[:count - first] = samples[first:]
        self._size += count

    def pop_frame(self):
        if self._size < FRAME:
            # A model under-run must not be hidden by a zero-padded response:
            # that would truncate its continuous output timeline.
            fail("model output under-run")
        first = min(FRAME, MAX_FIFO - self._start)
        output = np.empty(FRAME, dtype=np.float32)
        output[:first] = self._samples[self._start:self._start + first]
        if first < FRAME:
            output[first:] = self._samples[:FRAME - first]
        self._start = (self._start + FRAME) % MAX_FIFO
        self._size -= FRAME
        return output


class SpeakerGate:
    """Causal, fail-closed target-presence attenuation after VoxLock."""

    def __init__(self, models, reference_samples):
        model_path = os.path.join(models, SPEAKER_MODEL)
        if not os.path.isfile(model_path):
            fail("missing required speaker gate model")
        try:
            with quiet_native_stderr():
                config = sherpa_onnx.SpeakerEmbeddingExtractorConfig()
                config.model = model_path
                config.num_threads = GATE_THREADS
                config.provider = "cpu"
                self._extractor = sherpa_onnx.SpeakerEmbeddingExtractor(config)
            enrollment = self._embedding(reference_samples.astype(np.float32) / 32768.0)
        except SystemExit:
            raise
        except Exception:
            fail("cannot initialize speaker gate")
        if enrollment is None:
            fail("cannot initialize speaker gate")
        self._enrollment = enrollment
        self._audio = np.zeros(GATE_WINDOW, dtype=np.float32)
        self._jobs = queue.Queue(maxsize=1)
        self._results = queue.Queue(maxsize=1)
        self._closed = False
        self._worker = threading.Thread(target=self._verify_loop, name="voxlock-speaker-gate", daemon=True)
        self._worker.start()
        self.reset()

    def reset(self):
        self._generation = getattr(self, "_generation", 0) + 1
        if hasattr(self, "_results"):
            while True:
                try:
                    self._results.get_nowait()
                except queue.Empty:
                    break
        if hasattr(self, "_jobs"):
            while True:
                try:
                    self._jobs.get_nowait()
                except queue.Empty:
                    break
        self._write = 0
        self._count = 0
        self._since_update = 0
        self._clock = 0
        self._serial = 0
        self._inflight = None
        self._gain = GATE_FLOOR_GAIN
        self._applied_gain = GATE_FLOOR_GAIN
        self._present = False

    def close(self):
        self._closed = True
        try:
            self._jobs.put_nowait(None)
        except queue.Full:
            pass
        self._worker.join(timeout=0.25)

    def _verify_loop(self):
        while True:
            job = self._jobs.get()
            if job is None:
                return
            generation, serial, audio = job
            try:
                query = self._embedding(audio)
                if query is None:
                    raise ValueError("invalid embedding")
                score = float(np.dot(self._enrollment, query))
                if not np.isfinite(score):
                    raise ValueError("non-finite score")
                result = (generation, serial, score, None)
            except Exception:
                result = (generation, serial, None, "speaker gate inference failed")
            if self._closed or generation != self._generation:
                continue
            # A result cannot normally be pending while another job is in
            # flight. If reset invalidated it before the worker completed,
            # discard it rather than letting it block a current generation.
            try:
                self._results.put_nowait(result)
            except queue.Full:
                pass

    def _embedding(self, samples):
        stream = self._extractor.create_stream()
        stream.accept_waveform(SAMPLE_RATE, samples)
        if not self._extractor.is_ready(stream):
            return None
        embedding = np.asarray(self._extractor.compute(stream), dtype=np.float32)
        if embedding.ndim != 1 or not len(embedding) or not np.isfinite(embedding).all():
            return None
        norm = float(np.sqrt(np.dot(embedding, embedding)))
        if not np.isfinite(norm) or norm <= 1e-12:
            return None
        return embedding / norm

    def _trailing_audio(self):
        if self._write == 0:
            return self._audio.copy()
        return np.concatenate((self._audio[self._write:], self._audio[:self._write]))

    def _append(self, samples):
        count = len(samples)
        if count > GATE_WINDOW:
            samples = samples[-GATE_WINDOW:]
            count = GATE_WINDOW
        first = min(count, GATE_WINDOW - self._write)
        self._audio[self._write:self._write + first] = samples[:first]
        if count > first:
            self._audio[:count - first] = samples[first:]
        self._write = (self._write + count) % GATE_WINDOW
        self._count = min(GATE_WINDOW, self._count + count)
        self._since_update += count

    def _set_score(self, score):
        # Schmitt hysteresis around the universal signed-cosine midpoint:
        # retain presence through small score noise, but require a higher
        # score to open from the fail-closed state.
        if self._present:
            self._present = score >= GATE_MIDPOINT - GATE_HYSTERESIS
        else:
            self._present = score >= GATE_MIDPOINT + GATE_HYSTERESIS

    def _smooth(self):
        target_gain = 1.0 if self._present else GATE_FLOOR_GAIN
        self._gain += GATE_SMOOTHING * (target_gain - self._gain)

    def _collect_result(self):
        while True:
            try:
                generation, serial, score, error = self._results.get_nowait()
            except queue.Empty:
                return
            # A score is meaningful only for the exact reset generation and
            # outstanding copied window that submitted it.
            if self._inflight is None or (generation, serial) != self._inflight[:2]:
                continue
            self._inflight = None
            if error is not None:
                fail(error)
            self._set_score(score)
            self._smooth()

    def _update(self):
        self._collect_result()
        if self._count < GATE_WINDOW:
            return
        if self._inflight is not None:
            age = self._clock - self._inflight[2]
            if age >= GATE_TIMEOUT_SAMPLES:
                fail("speaker gate inference timed out")
            if age >= GATE_STALE_SAMPLES:
                self._present = False
                self._smooth()
            return
        audio = self._trailing_audio()
        rms = float(np.sqrt(np.mean(audio * audio)))
        if not np.isfinite(rms):
            fail("speaker gate invalid audio")
        if rms < GATE_RMS_FLOOR:
            self._present = False
            self._smooth()
            return
        self._serial += 1
        self._inflight = (self._generation, self._serial, self._clock)
        try:
            # Copy before handing off: the ring is overwritten continuously by
            # the audio path while the C++ extractor runs outside it.
            self._jobs.put_nowait((self._generation, self._serial, audio.copy()))
        except queue.Full:
            fail("speaker gate worker backlog")

    def process(self, samples):
        """Update from causal output history and attenuate this output block."""
        self._clock += len(samples)
        self._collect_result()
        self._append(samples)
        if self._since_update >= GATE_UPDATE:
            self._since_update %= GATE_UPDATE
            self._update()
        # A confidence update occurs only every 200 ms. Ramp each resulting
        # change through the following native block rather than stepping gain
        # at its first sample, which prevents a discontinuity/click.
        previous = self._applied_gain
        self._applied_gain = self._gain
        if len(samples) < 2 or previous == self._gain:
            return samples * self._gain
        return samples * np.linspace(previous, self._gain, len(samples), dtype=np.float32)


def make_denoiser(models, reference):
    chunk = os.path.join(models, "chunk_int8.onnx")
    enroll = os.path.join(models, "enroll.onnx")
    if not os.path.isfile(chunk) or not os.path.isfile(enroll):
        fail("missing required int8 VoxLock model files")
    try:
        with quiet_native_stderr():
            voxlock = sherpa_onnx.OfflineSpeechDenoiserVoxLockModelConfig(enroll, chunk, reference)
            # Four threads and four 10-ms frames make the int8 model faster
            # than real time on the supported CPU baseline. Wire framing stays
            # 160 samples; the caller pipelines one native batch.
            model = sherpa_onnx.OfflineSpeechDenoiserModelConfig(voxlock=voxlock, num_threads=4)
            return sherpa_onnx.OnlineSpeechDenoiser(sherpa_onnx.OnlineSpeechDenoiserConfig(model))
    except Exception:
        fail("cannot initialize VoxLock model")


def reset_checked(denoiser, fifo, gate):
    try:
        denoiser.reset()
    except Exception:
        fail("VoxLock reset failed")
    fifo.reset()
    gate.reset()


def warm_up(denoiser):
    """Compile/prime native state before publishing READY to the worker."""
    try:
        silence = np.zeros(BATCH_SAMPLES, dtype=np.float32)
        first = np.asarray(denoiser.run(silence, SAMPLE_RATE).samples, dtype=np.float32)
        second = np.asarray(denoiser.run(silence, SAMPLE_RATE).samples, dtype=np.float32)
    except Exception:
        fail("VoxLock warm-up failed")
    # These counts are the real int8 stream contract after a reset at 640-sample
    # cadence; a different result would invalidate the fixed playout FIFO.
    if len(first) != 256 or len(second) != BATCH_SAMPLES or not np.isfinite(first).all() or not np.isfinite(second).all():
        fail("VoxLock warm-up failed")


def enrollment_guard(denoiser):
    """Reject native auto-enrollment before it can consume microphone audio."""
    try:
        probe = np.zeros(FRAME, dtype=np.float32)
        if len(denoiser.run(probe, SAMPLE_RATE).samples) != 0:
            fail("VoxLock enrollment probe failed")
    except SystemExit:
        raise
    except Exception:
        fail("VoxLock enrollment probe failed")


def main():
    if sherpa_onnx.__version__ != "2.0.1":
        fail("requires sherpa-onnx==2.0.1")
    models = os.environ.get("OPENKRISP_VOXLOCK_MODELS")
    reference = os.environ.get("OPENKRISP_VOXLOCK_REFERENCE")
    if not models or not reference or not os.path.isabs(models) or not os.path.isabs(reference):
        fail("models and reference must be explicit absolute paths")
    reference_samples = load_reference(reference)
    denoiser = make_denoiser(models, reference)
    gate = SpeakerGate(models, reference_samples)
    fifo = OutputFifo()

    # A configured reference must make native VoxLock's 10-ms enrollment probe
    # empty. This detects accidental auto-enrollment, which otherwise lets the
    # first microphone frame become the speaker reference. Reset afterwards so
    # the probe cannot affect live state.
    enrollment_guard(denoiser)
    reset_checked(denoiser, fifo, gate)
    warm_up(denoiser)
    reset_checked(denoiser, fifo, gate)

    sys.stdout.buffer.write(b"READY")
    sys.stdout.buffer.flush()
    pending = []
    while True:
        try:
            command = exact(sys.stdin.buffer, 1)
        except EOFError:
            gate.close()
            return
        if command == b"P":
            try:
                input_frame = np.frombuffer(exact(sys.stdin.buffer, FRAME * 4), dtype="<f4")
            except EOFError:
                fail("truncated process frame")
            if not np.isfinite(input_frame).all():
                fail("non-finite PCM")
            pending.append(input_frame)
            if len(pending) < BATCH_FRAMES:
                # The wire transport pipelines four P frames before reading
                # their four O responses. Do not fabricate per-frame model
                # output while waiting for the native batch.
                continue
            try:
                batch = np.concatenate(pending)
                model_output = np.asarray(denoiser.run(batch, SAMPLE_RATE).samples, dtype=np.float32)
            except Exception:
                fail("VoxLock processing failed")
            if model_output.ndim != 1 or not np.isfinite(model_output).all():
                fail("invalid model output")
            fifo.append(gate.process(model_output))
            responses = bytearray()
            for _ in range(BATCH_FRAMES):
                responses.extend(b"O")
                responses.extend(fifo.pop_frame().astype("<f4", copy=False).tobytes())
            pending.clear()
            sys.stdout.buffer.write(responses)
            sys.stdout.buffer.flush()
        elif command == b"R":
            if pending:
                fail("reset within pending input batch")
            reset_checked(denoiser, fifo, gate)
            sys.stdout.buffer.write(b"R")
            sys.stdout.buffer.flush()
        elif command == b"Q":
            if pending:
                fail("quit within pending input batch")
            gate.close()
            return
        else:
            fail("unknown protocol command")


if __name__ == "__main__":
    main()
