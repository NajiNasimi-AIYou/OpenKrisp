#!/usr/bin/env python3
"""Reproducible, offline VoxLock two-speaker benchmark.

The only inference path used here is audio-engine's ignored
``benchmark_voxlock_stream`` test.  This script only prepares inputs, invokes
that test, and reports reference-based *proxies*; it is not a quality claim.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import time
import wave
from pathlib import Path

import numpy as np

SAMPLE_RATE = 48_000
REFERENCE_RATE = 16_000
FRAME = 480
ARCHIVE_MD5 = "42e2234ba48799c1f50f24a7926300a1"
ARCHIVE_URL = "https://www.openslr.org/resources/12/dev-clean.tar.gz"
# Each enrollment/evaluation recording is distinct.  Evaluation lengths are
# deliberately close (about 9 seconds) so swapping targets changes no mixture.
SPEAKERS = {
    "2277": {"enroll": "2277-149896-0026.flac", "eval": "2277-149874-0014.flac"},
    "2035": {"enroll": "2035-147960-0001.flac", "eval": "2035-147960-0000.flac"},
}


def fail(message: str) -> "None":
    raise RuntimeError(message)


def run(command: list[str], *, env: dict[str, str] | None = None,
        cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, env=env, cwd=cwd)


def md5(path: Path) -> str:
    digest = hashlib.md5()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def fetch_dataset(root: Path, no_download: bool) -> Path:
    archive = root / "dev-clean.tar.gz"
    if not archive.exists():
        if no_download:
            fail(f"missing {archive}; rerun without --no-download to fetch OpenSLR dev-clean")
        root.mkdir(parents=True, exist_ok=True)
        print(f"Downloading {ARCHIVE_URL}")
        run(["curl", "--fail", "--location", "--retry", "3", "--output", str(archive), ARCHIVE_URL])
    actual = md5(archive)
    if actual != ARCHIVE_MD5:
        fail(f"OpenSLR archive MD5 is {actual}, expected {ARCHIVE_MD5}; remove it and retry")
    extract = root / "librispeech" / "LibriSpeech" / "dev-clean"
    if not extract.exists():
        with tarfile.open(archive, "r:gz") as contents:
            required = [member for member in contents.getmembers()
                        if member.name.startswith("LibriSpeech/dev-clean/2277/")
                        or member.name.startswith("LibriSpeech/dev-clean/2035/")]
            destination_root = (root / "librispeech").resolve()
            for member in required:
                # Avoid extractall/filter API version differences and never honor
                # links or archive-controlled paths outside this scratch root.
                if not member.isfile():
                    continue
                destination = (destination_root / member.name).resolve()
                try:
                    destination.relative_to(destination_root)
                except ValueError:
                    fail(f"unsafe archive member path: {member.name}")
                source = contents.extractfile(member)
                if source is None:
                    fail(f"cannot read archive member: {member.name}")
                destination.parent.mkdir(parents=True, exist_ok=True)
                with source, destination.open("wb") as output:
                    shutil.copyfileobj(source, output)
    return extract


def locate(root: Path, filename: str) -> Path:
    matches = list(root.rglob(filename))
    if len(matches) != 1:
        fail(f"expected exactly one {filename} beneath {root}, found {len(matches)}")
    return matches[0]


def decode(source: Path, rate: int) -> np.ndarray:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        fail("ffmpeg is required to decode the official FLAC corpus; install it and retry")
    result = subprocess.run([ffmpeg, "-v", "error", "-i", str(source), "-ac", "1", "-ar", str(rate),
                             "-f", "f32le", "pipe:1"], check=True, stdout=subprocess.PIPE)
    samples = np.frombuffer(result.stdout, dtype="<f4").copy()
    if not len(samples):
        fail(f"ffmpeg decoded no samples from {source}")
    return samples


def write_pcm16_wav(path: Path, data: np.ndarray, rate: int = REFERENCE_RATE) -> None:
    clipped = np.clip(data, -1.0, 1.0 - 1 / 32768)
    with wave.open(str(path), "wb") as output:
        output.setnchannels(1)
        output.setsampwidth(2)
        output.setframerate(rate)
        output.writeframes((clipped * 32768).astype("<i2").tobytes())


def equal_level_mix(target: np.ndarray, interferer: np.ndarray) -> tuple[np.ndarray, np.ndarray, np.ndarray, dict[str, float]]:
    length = min(len(target), len(interferer))
    target, interferer = target[:length].astype(np.float64), interferer[:length].astype(np.float64)
    target_rms = math.sqrt(float(np.mean(target * target)))
    interferer_rms = math.sqrt(float(np.mean(interferer * interferer)))
    if not target_rms or not interferer_rms:
        fail("selected evaluation recording is silent")
    # Equalize each stem to a conservative 0.08 RMS then apply one shared peak
    # gain. Reversing target/interferer therefore yields identical mixture bytes.
    target_gain, interferer_gain = 0.08 / target_rms, 0.08 / interferer_rms
    target *= target_gain
    interferer *= interferer_gain
    mixture = target + interferer
    shared_peak_gain = min(1.0, 0.95 / max(float(np.max(np.abs(mixture))), 1e-12))
    target *= shared_peak_gain
    interferer *= shared_peak_gain
    mixture *= shared_peak_gain
    return (target.astype(np.float32), interferer.astype(np.float32), mixture.astype(np.float32),
            {"target_stem_gain": target_gain * shared_peak_gain,
             "interferer_stem_gain": interferer_gain * shared_peak_gain,
             "shared_peak_gain": shared_peak_gain, "mixture_peak": float(np.max(np.abs(mixture)))})


def pad_frames(samples: np.ndarray) -> np.ndarray:
    padded = np.pad(samples, (0, (-len(samples)) % FRAME))
    return np.pad(padded, (0, SAMPLE_RATE // 2))  # 500 ms drain tail


def invoke_driver(repo: Path, input_path: Path, output_path: Path, reference: Path, driver: str) -> dict[str, object]:
    env = os.environ.copy()
    env.update({
        "OPENKRISP_VOXLOCK_BENCH_INPUT": str(input_path.resolve()),
        "OPENKRISP_VOXLOCK_BENCH_OUTPUT": str(output_path.resolve()),
        "OPENKRISP_VOXLOCK_REFERENCE": str(reference.resolve()),
    })
    started = time.monotonic()
    test_name = "benchmark_voxlock_graph" if driver == "graph" else "benchmark_voxlock_stream"
    result = run(["cargo", "test", "--release", "-p", "audio-engine", "--lib", test_name,
                  "--", "--ignored", "--nocapture"], env=env, cwd=repo)
    if not re.search(r"test result: ok\.\s+1 passed;", result.stdout):
        fail(f"cargo did not run exactly one {test_name} test\n" + result.stdout)
    wall = time.monotonic() - started
    match = re.search(r"VOXLOCK_BENCHMARK_STAGE=(\{.*?\})", result.stdout)
    if not match:
        fail("native benchmark did not emit VOXLOCK_BENCHMARK_STAGE JSON\n" + result.stdout)
    try:
        if not output_path.is_file() or output_path.stat().st_size == 0:
            fail("native benchmark produced no output buffer")
        stage = json.loads(match.group(1))
        stage["cargo_wall_seconds"] = wall
        return stage
    except (ValueError, TypeError) as error:
        fail(f"invalid native benchmark stage record: {error}")


def best_alignment(output: np.ndarray, reference: np.ndarray, expected: int) -> tuple[int, np.ndarray, float]:
    """Sample-accurate, signed FFT cross-correlation near reported latency."""
    radius = SAMPLE_RATE // 4
    low, high = max(0, expected - radius), min(len(output) - SAMPLE_RATE, expected + radius)
    usable = min(len(reference), len(output) - low)
    if usable < SAMPLE_RATE:
        fail("native output is too short for a one-second aligned evaluation")
    reference = reference[:usable].astype(np.float64) - np.mean(reference[:usable])
    signal = output.astype(np.float64) - np.mean(output)
    fft_size = 1 << (len(signal) + usable - 2).bit_length()
    correlation = np.fft.irfft(np.fft.rfft(signal, fft_size) * np.fft.rfft(reference[::-1], fft_size), fft_size)
    candidates = correlation[usable - 1 + low:usable + high]
    best_offset = low + int(np.argmax(candidates))
    return best_offset, output[best_offset:best_offset + usable], float(candidates[best_offset - low])


def db(value: float) -> float:
    return 20.0 * math.log10(max(abs(value), 1e-12))


def si_sdr(estimate: np.ndarray, target: np.ndarray) -> float:
    target = target.astype(np.float64) - np.mean(target)
    estimate = estimate.astype(np.float64) - np.mean(estimate)
    projection = np.dot(estimate, target) * target / max(np.dot(target, target), 1e-12)
    return 10.0 * math.log10(max(np.dot(projection, projection), 1e-12) /
                               max(np.dot(estimate - projection, estimate - projection), 1e-12))


def separation_metrics(output: np.ndarray, target: np.ndarray, interferer: np.ndarray) -> dict[str, float]:
    count = min(len(output), len(target), len(interferer))
    basis = np.column_stack((target[:count], interferer[:count])).astype(np.float64)
    coefficients, *_ = np.linalg.lstsq(basis, output[:count].astype(np.float64), rcond=None)
    # Input coefficients are exactly 1 after equal-level preparation.
    target_gain, interferer_gain = map(float, coefficients)
    return {
        "target_projection_gain": target_gain,
        "interferer_projection_gain": interferer_gain,
        "target_retention_db": db(target_gain),
        "interferer_attenuation_db": -db(interferer_gain),
        "target_interferer_ratio_improvement_db": db(target_gain) - db(interferer_gain),
        "si_sdr_db": si_sdr(output[:count], target[:count]),
    }


def interferer_only_metrics(output: np.ndarray, interferer: np.ndarray) -> dict[str, float]:
    count = min(len(output), len(interferer))
    gain = float(np.dot(output[:count], interferer[:count]) /
                 max(np.dot(interferer[:count], interferer[:count]), 1e-12))
    input_rms = math.sqrt(float(np.mean(interferer[:count].astype(np.float64) ** 2)))
    output_rms = math.sqrt(float(np.mean(output[:count].astype(np.float64) ** 2)))
    full_rms_attenuation_db = 20.0 * math.log10(max(input_rms, 1e-12) / max(output_rms, 1e-12))
    if not math.isfinite(full_rms_attenuation_db):
        fail("bystander-only full-RMS attenuation is not finite")
    return {"interferer_projection_gain": gain, "interferer_attenuation_db": -db(gain),
            "bystander_only_input_rms": input_rms, "bystander_only_output_rms": output_rms,
            "bystander_only_full_rms_attenuation_db": full_rms_attenuation_db}


def pure_target_metrics(output: np.ndarray, target: np.ndarray) -> dict[str, float]:
    count = min(len(output), len(target))
    gain = float(np.dot(output[:count], target[:count]) /
                 max(np.dot(target[:count], target[:count]), 1e-12))
    return {"pure_target_projection_gain": gain, "pure_target_retention_db": db(gain),
            "pure_target_si_sdr_db": si_sdr(output[:count], target[:count])}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--work-dir", type=Path, default=Path("../runtime/voice-smoke"),
                        help="ignored scratch directory (default: ../runtime/voice-smoke relative to repo)")
    parser.add_argument("--no-download", action="store_true", help="fail instead of downloading OpenSLR data")
    parser.add_argument("--prepare-only", action="store_true", help="write stimuli and manifest but do not run Rust")
    parser.add_argument("--driver", choices=("graph", "stage"), default="graph",
                        help="production full graph (default) or isolated VoxLock stage")
    args = parser.parse_args()
    repo = Path(__file__).resolve().parents[1]
    root = args.work_dir.resolve() if args.work_dir.is_absolute() else (repo / args.work_dir).resolve()
    source_root = fetch_dataset(root, args.no_download)
    run_dir = root / "benchmark" / args.driver
    run_dir.mkdir(parents=True, exist_ok=True)
    references: dict[str, Path] = {}
    evaluations: dict[str, np.ndarray] = {}
    manifest: dict[str, object] = {"dataset": {"url": ARCHIVE_URL, "md5": ARCHIVE_MD5}, "speakers": SPEAKERS,
                                   "format": {"input": "f32le mono 48000 Hz", "reference": "PCM16 WAV mono 16000 Hz"}}
    for speaker, clips in SPEAKERS.items():
        enroll, evaluation = locate(source_root / speaker, clips["enroll"]), locate(source_root / speaker, clips["eval"])
        enroll_samples, evaluations[speaker] = decode(enroll, REFERENCE_RATE), decode(evaluation, SAMPLE_RATE)
        duration = len(enroll_samples) / REFERENCE_RATE
        if not 3 <= duration <= 30:
            fail(f"{enroll.name} enrollment duration is {duration:.2f}s, expected 3--30s")
        references[speaker] = run_dir / f"reference-{speaker}-16k-pcm16.wav"
        write_pcm16_wav(references[speaker], enroll_samples)
        manifest.setdefault("clip_durations_seconds", {})[speaker] = {"enrollment": duration,
            "evaluation": len(evaluations[speaker]) / SAMPLE_RATE}
        manifest.setdefault("reference_sha256", {})[speaker] = hashlib.sha256(references[speaker].read_bytes()).hexdigest()
    (run_dir / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    if args.prepare_only:
        print(json.dumps({"prepared": str(run_dir), "manifest": manifest}, indent=2))
        return 0
    results: dict[str, object] = {"method": "Reference-based linear projections and SI-SDR are diagnostic proxies, not MOS or absolute speech quality.",
                                  "machine": {"platform": platform.platform(), "python": sys.version, "numpy": np.__version__},
                                  "driver": args.driver,
                                  "stimuli": manifest, "runs": {}}
    shared_overlap_sha256: str | None = None
    for target_id, interferer_id in (("2277", "2035"), ("2035", "2277")):
        target, interferer, mixture, gains = equal_level_mix(evaluations[target_id], evaluations[interferer_id])
        target_alignment: int | None = None
        for case, signal in (("pure", target), ("overlap", mixture), ("interferer_only", interferer)):
            input_path, output_path = run_dir / f"{case}-{target_id}-input.f32le", run_dir / f"{case}-{target_id}-output.f32le"
            padded = pad_frames(signal)
            padded.astype("<f4").tofile(input_path)
            input_sha256 = hashlib.sha256(input_path.read_bytes()).hexdigest()
            if case == "overlap":
                if shared_overlap_sha256 is None:
                    shared_overlap_sha256 = input_sha256
                elif input_sha256 != shared_overlap_sha256:
                    fail("swapped target directions did not receive byte-identical overlap mixture")
            stage = invoke_driver(repo, input_path, output_path, references[target_id], args.driver)
            output = np.fromfile(output_path, dtype="<f4")
            latency = int(stage["latency_frames"])
            if len(output) < latency + len(signal):
                fail(f"native output is unexpectedly short ({len(output)} samples; need {latency + len(signal)})")
            if case == "pure":
                offset, aligned, signed_correlation = best_alignment(output, target, latency)
                target_alignment = offset
            else:
                assert target_alignment is not None
                offset = target_alignment
                aligned = output[offset:offset + min(len(target), len(output) - offset)]
                signed_correlation = None
            before_wav = run_dir / f"{case}-target-{target_id}-before.wav"
            after_wav = run_dir / f"{case}-target-{target_id}-after-aligned.wav"
            write_pcm16_wav(before_wav, signal, SAMPLE_RATE)
            write_pcm16_wav(after_wav, aligned, SAMPLE_RATE)
            record: dict[str, object] = {"target": target_id, "interferer": interferer_id, "case": case,
                "input_samples": len(padded), "output_samples": len(output), "input_sha256": input_sha256,
                "mixture_gains": gains,
                "artifacts": {"before_wav": str(before_wav), "after_aligned_wav": str(after_wav),
                              "raw_input_f32le": str(input_path), "raw_output_f32le": str(output_path)},
                "driver": stage, "alignment": {"driver_latency_frames": latency, "correlation_offset_frames": offset,
                "signed_target_correlation": signed_correlation, "difference_frames": offset - latency,
                "difference_ms": 1000 * (offset - latency) / SAMPLE_RATE},
                "steady_state_rtf": float(stage["elapsed_seconds"]) / (len(padded) / SAMPLE_RATE)}
            if case == "pure":
                record.update(pure_target_metrics(aligned, target[:len(aligned)]))
            elif case == "overlap":
                record.update(separation_metrics(aligned, target[:len(aligned)], interferer[:len(aligned)]))
            else:
                record.update(interferer_only_metrics(aligned, interferer[:len(aligned)]))
            results["runs"][f"{case}-target-{target_id}"] = record
    gates: dict[str, object] = {"thresholds": {"minimum_target_retention_db": -12.0,
        "minimum_interferer_attenuation_db": 3.0, "minimum_ratio_improvement_db": 6.0,
        "minimum_bystander_only_full_rms_attenuation_db": 6.0,
        "maximum_steady_state_rtf": 1.0}, "directions": {}, "pass": True}
    for target_id in ("2277", "2035"):
        overlap = results["runs"][f"overlap-target-{target_id}"]
        pure = results["runs"][f"pure-target-{target_id}"]
        bystander_only = results["runs"][f"interferer_only-target-{target_id}"]
        passed = (pure["pure_target_projection_gain"] > 0 and
                  pure["pure_target_retention_db"] >= gates["thresholds"]["minimum_target_retention_db"] and
                  overlap["target_projection_gain"] > 0 and
                  overlap["target_retention_db"] >= gates["thresholds"]["minimum_target_retention_db"] and
                  overlap["interferer_attenuation_db"] >= gates["thresholds"]["minimum_interferer_attenuation_db"] and
                  overlap["target_interferer_ratio_improvement_db"] >= gates["thresholds"]["minimum_ratio_improvement_db"] and
                  bystander_only["bystander_only_full_rms_attenuation_db"] >= gates["thresholds"]["minimum_bystander_only_full_rms_attenuation_db"] and
                  overlap["steady_state_rtf"] < gates["thresholds"]["maximum_steady_state_rtf"])
        gates["directions"][target_id] = {"pass": passed}
        gates["pass"] = gates["pass"] and passed
    results["gates"] = gates
    (run_dir / "results.json").write_text(json.dumps(results, indent=2) + "\n")
    lines = ["# VoxLock reproducible benchmark", "", "These values are reference-based diagnostic proxies, not a claim of absolute speech quality or real-call quality.",
             "", "## Enforced gates", "", "```json", json.dumps(gates, indent=2), "```", ""]
    for name, value in results["runs"].items():
        lines.extend([f"## {name}", "", "```json", json.dumps(value, indent=2), "```", ""])
    (run_dir / "REPORT.md").write_text("\n".join(lines))
    print(f"Wrote {run_dir / 'REPORT.md'} and {run_dir / 'results.json'}; gates={'PASS' if gates['pass'] else 'FAIL'}")
    return 0 if gates["pass"] else 2


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except subprocess.CalledProcessError as error:
        print(f"voxlock benchmark command failed: {error}\n{error.stdout or ''}", file=sys.stderr)
        raise SystemExit(1)
    except RuntimeError as error:
        print(f"voxlock benchmark: {error}", file=sys.stderr)
        raise SystemExit(1)
