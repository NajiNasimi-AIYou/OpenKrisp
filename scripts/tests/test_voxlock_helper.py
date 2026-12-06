"""Dependency-free regression coverage for the embedded VoxLock helper."""

import importlib.util
import io
import math
import queue
import struct
import sys
import tempfile
import types
import unittest
from contextlib import redirect_stderr
from pathlib import Path


HELPER = Path(__file__).resolve().parents[2] / "crates/audio-engine/src/voxlock_helper.py"


class FakeArray(list):
    ndim = 1

    def astype(self, _dtype, copy=True):
        return self

    def copy(self):
        return FakeArray(self)

    def __mul__(self, other):
        return FakeArray(value * other_value for value, other_value in zip(self, other)) if isinstance(other, list) else FakeArray(value * other for value in self)

    def __truediv__(self, other):
        return FakeArray(value / other for value in self)

    def tobytes(self):
        return struct.pack("<%df" % len(self), *self)

    def __setitem__(self, key, value):
        if isinstance(key, slice) and not isinstance(value, (list, tuple, FakeArray)):
            value = [value] * len(range(*key.indices(len(self))))
        super().__setitem__(key, value)


class Finite:
    def __init__(self, values):
        self.values = values

    def all(self):
        return all(math.isfinite(value) for value in self.values)


class FakeNumpy(types.SimpleNamespace):
    float32 = "float32"
    int64 = "int64"

    @staticmethod
    def zeros(count, dtype=None):
        return FakeArray([0.0] * count)

    @staticmethod
    def empty(count, dtype=None):
        return FakeArray([0.0] * count)

    @staticmethod
    def frombuffer(data, dtype=None):
        if dtype == "<i2":
            return FakeArray(struct.unpack("<%dh" % (len(data) // 2), data))
        return FakeArray(struct.unpack("<%df" % (len(data) // 4), data))

    @staticmethod
    def asarray(values, dtype=None):
        return values if isinstance(values, FakeArray) else FakeArray(values)

    @staticmethod
    def concatenate(parts):
        return FakeArray(value for part in parts for value in part)

    @staticmethod
    def isfinite(values):
        return Finite(values)

    @staticmethod
    def mean(values):
        return sum(values) / len(values)

    @staticmethod
    def dot(left, right):
        return sum(a * b for a, b in zip(left, right))

    @staticmethod
    def sqrt(value):
        return math.sqrt(value)

    @staticmethod
    def linspace(start, stop, count, dtype=None):
        if count == 1:
            return FakeArray([stop])
        return FakeArray(start + (stop - start) * index / (count - 1) for index in range(count))


def load_helper():
    """Load helper under lightweight fake optional dependencies for CI."""
    old_numpy = sys.modules.get("numpy")
    old_sherpa = sys.modules.get("sherpa_onnx")
    sys.modules["numpy"] = FakeNumpy()
    sys.modules["sherpa_onnx"] = types.SimpleNamespace(__version__="2.0.1")
    try:
        spec = importlib.util.spec_from_file_location("voxlock_helper_unit", HELPER)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        if old_numpy is None:
            del sys.modules["numpy"]
        else:
            sys.modules["numpy"] = old_numpy
        if old_sherpa is None:
            del sys.modules["sherpa_onnx"]
        else:
            sys.modules["sherpa_onnx"] = old_sherpa


def chunk(name, payload):
    return name + struct.pack("<I", len(payload)) + payload + (b"\0" if len(payload) & 1 else b"")


def pcm_wav(metadata=True):
    fmt = struct.pack("<HHIIHH", 1, 1, 16000, 32000, 2, 16)
    pcm = struct.pack("<48000h", *([100] * 48000))
    body = chunk(b"fmt ", fmt)
    if metadata:
        body += chunk(b"JUNK", b"odd") + chunk(b"LIST", b"INFO") + chunk(b"bext", b"metadata")
    body += chunk(b"data", pcm)
    return b"RIFF" + struct.pack("<I", len(body) + 4) + b"WAVE" + body


class FakeResult:
    def __init__(self, samples):
        self.samples = samples


class FakeDenoiser:
    def __init__(self, outputs):
        self.outputs = list(outputs)
        self.calls = []

    def run(self, samples, rate):
        self.calls.append((list(samples), rate))
        return FakeResult(self.outputs.pop(0))


class FakeEmbeddingStream:
    def accept_waveform(self, rate, samples):
        self.rate = rate
        self.samples = samples


class FakeExtractor:
    def __init__(self, embeddings):
        self.embeddings = list(embeddings)

    def create_stream(self):
        return FakeEmbeddingStream()

    def is_ready(self, stream):
        return stream.rate == 16000 and bool(stream.samples)

    def compute(self, stream):
        return self.embeddings.pop(0)


class VoxLockHelperTests(unittest.TestCase):
    def setUp(self):
        self.helper = load_helper()

    def test_accepts_bounded_standard_metadata_and_rejects_truncation(self):
        with tempfile.TemporaryDirectory() as directory:
            valid = Path(directory) / "metadata.wav"
            broken = Path(directory) / "truncated.wav"
            valid.write_bytes(pcm_wav(metadata=True))
            broken.write_bytes(pcm_wav(metadata=True)[:-1])
            self.helper.load_reference(valid)
            with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
                self.helper.load_reference(broken)
            self.assertEqual(error.exception.code, 2)

    def test_auto_enrollment_probe_fails_closed(self):
        dry = FakeDenoiser([FakeArray([0.0] * 160)])
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as error:
            self.helper.enrollment_guard(dry)
        self.assertEqual(error.exception.code, 2)
        self.assertEqual(len(dry.calls), 1)

    def test_warm_up_and_fifo_preserve_the_fixed_delay(self):
        denoiser = FakeDenoiser([FakeArray([0.0] * 256), FakeArray([0.0] * 640)])
        self.helper.warm_up(denoiser)
        self.assertEqual([len(call[0]) for call in denoiser.calls], [640, 640])

        fifo = self.helper.OutputFifo()
        self.assertEqual(fifo.pop_frame(), FakeArray([0.0] * 160))
        self.assertEqual(fifo.pop_frame(), FakeArray([0.0] * 160))
        self.assertEqual(fifo.pop_frame(), FakeArray([0.0] * 160))
        fifo.append(FakeArray(range(256)))
        self.assertEqual(fifo.pop_frame(), FakeArray(range(160)))
        self.assertEqual(fifo._size, 96)
        fifo.reset()
        self.assertEqual(fifo.pop_frame(), FakeArray([0.0] * 160))

    def test_speaker_gate_inflight_result_reset_and_failure_are_fail_closed(self):
        gate = self.helper.SpeakerGate.__new__(self.helper.SpeakerGate)
        gate._extractor = FakeExtractor([FakeArray([1.0, 0.0]), FakeArray([0.0, 1.0])])
        gate._enrollment = FakeArray([1.0, 0.0])
        gate._audio = FakeArray([0.0] * self.helper.GATE_WINDOW)
        gate._jobs = queue.Queue(maxsize=1)
        gate._results = queue.Queue(maxsize=1)
        gate.reset()
        self.assertEqual(gate._gain, self.helper.GATE_FLOOR_GAIN)

        # A full window submits exactly one copied job and retains the prior
        # fail-closed gain until the bounded worker result is collected.
        opened = gate.process(FakeArray([0.1] * self.helper.GATE_WINDOW))
        self.assertIsNotNone(gate._inflight)
        self.assertEqual(gate._jobs.qsize(), 1)
        self.assertEqual(opened[0], 0.1 * self.helper.GATE_FLOOR_GAIN)
        generation, serial, _ = gate._inflight
        gate._jobs.get_nowait()
        gate._results.put((generation, serial, 1.0, None))
        opened = gate.process(FakeArray([0.1] * self.helper.GATE_UPDATE))
        self.assertTrue(gate._present)
        self.assertGreater(gate._gain, self.helper.GATE_FLOOR_GAIN)
        self.assertAlmostEqual(opened[0], 0.1 * self.helper.GATE_FLOOR_GAIN)

        # A score from an older reset generation is discarded, never reused.
        old_generation = gate._generation
        gate.reset()
        gate._results.put((old_generation, serial, 1.0, None))
        gate.process(FakeArray([0.1] * self.helper.GATE_UPDATE))
        self.assertFalse(gate._present)

        # An error belonging to the active in-flight job fails immediately.
        gate._inflight = (gate._generation, 99, gate._clock)
        gate._results.put((gate._generation, 99, None, "speaker gate inference failed"))
        with self.assertRaises(SystemExit) as error:
            gate.process(FakeArray([0.1] * self.helper.GATE_UPDATE))
        self.assertEqual(error.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
