# Experimental voice lock

**Keep my voice** is an opt-in, local experimental feature for emphasizing an enrolled
speaker when another person talks at the same time. It is **off by default**. It
can suppress parts of the enrolled person's voice, leak another voice, add
artifacts, and increase latency. Turn it off if it makes a call worse.

## Local setup

OpenKrisp does not download models or install Python packages. Set up the local
dependencies and absolute paths before enabling **Keep my voice**. The person
installing it chooses and verifies the local Python environment, package, and
model archive; those locally selected components receive microphone audio when
the feature is enabled.

1. Create a local virtual environment and install the official
   [`sherpa-onnx` package](https://pypi.org/project/sherpa-onnx/). This project
   has been exercised with:

   ```sh
   python3 -m venv /absolute/path/to/voxlock-venv
   /absolute/path/to/voxlock-venv/bin/python -m pip install "sherpa-onnx==2.0.1" numpy
   ```
2. Download the exact [VoxLock int8 archive](https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/sherpa-onnx-voxlock-int8.tar.bz2),
   verify SHA-256 `bcb947f9e8676d3e963f6048b0088505c84f0843bfdc88cb26dde3264d81570b`,
   and unpack it locally:

   ```sh
   curl --fail --location --output /absolute/path/to/sherpa-onnx-voxlock-int8.tar.bz2 \
     https://github.com/k2-fsa/sherpa-onnx/releases/download/speech-enhancement-models/sherpa-onnx-voxlock-int8.tar.bz2
   echo "bcb947f9e8676d3e963f6048b0088505c84f0843bfdc88cb26dde3264d81570b  /absolute/path/to/sherpa-onnx-voxlock-int8.tar.bz2" | shasum -a 256 -c -
   tar -xjf /absolute/path/to/sherpa-onnx-voxlock-int8.tar.bz2 -C /absolute/path/to
   ```

   This creates `/absolute/path/to/sherpa-onnx-voxlock-int8/`. Model files are
   not bundled with OpenKrisp; this checksum is verified by the installer before
   unpacking, not by the running app.
3. Download the required target-presence encoder into that **same** model directory:

   ```sh
   curl --fail --location --output /absolute/path/to/sherpa-onnx-voxlock-int8/wespeaker_en_voxceleb_resnet34_LM.onnx \
     https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx
   test "$(wc -c < /absolute/path/to/sherpa-onnx-voxlock-int8/wespeaker_en_voxceleb_resnet34_LM.onnx)" -eq 26530550
   echo "e9848563da86f263117134dfd7ad63c92355b37de492b55e325400c9d9c39012  /absolute/path/to/sherpa-onnx-voxlock-int8/wespeaker_en_voxceleb_resnet34_LM.onnx" | shasum -a 256 -c -
   ```
4. The downloaded archive's short README identifies the model origin and author,
   but does not bundle license or notice files. Read the upstream
   [VoxLock NOTICE](https://github.com/arbazsiddiqui/voxlock/blob/main/NOTICE)
   and [VoxLock README licensing information](https://github.com/arbazsiddiqui/voxlock/blob/main/README.md)
   and the [WeSpeaker pretrained-model terms](https://github.com/wenet-e2e/wespeaker/blob/master/docs/pretrained.md)
   and [ResNet34-LM model card](https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM), separately from [OpenKrisp's GPLv3 license](../LICENSE).
5. Record a local enrollment profile: a single-speaker **16 kHz, mono, PCM16
   WAV**, 3--30 seconds long. Use only a voice you are authorized to enroll.

Set all three variables to absolute paths before launching the app. Do not put
these paths in a checked-in `.env` file:

```sh
export OPENKRISP_VOXLOCK_PYTHON="/absolute/path/to/voxlock-venv/bin/python"
export OPENKRISP_VOXLOCK_MODELS="/absolute/path/to/sherpa-onnx-voxlock-int8"
export OPENKRISP_VOXLOCK_REFERENCE="/absolute/path/to/enrollment-16k-mono-pcm16.wav"
```

Launch the normal app from the same shell so it inherits the variables:

```sh
# macOS
/Applications/OpenKrisp.app/Contents/MacOS/openkrisp-desktop

# Linux
openkrisp-desktop
```

The app validates the paths and profile before creating the feature. If setup or
initialization fails, the route fails/stops instead of silently using a different
model or downloading one. Explicitly turn off **Keep my voice** and restart the
route to return to ordinary processing. To use isolation, open **Your microphone**,
enable **Keep my voice** while the microphone is stopped, then start the microphone.

VoxLock separates overlapping voices before ordinary noise reduction. WeSpeaker
checks roughly the last second of separated audio against your enrollment while
playback continues. Until the match is strong, OpenKrisp lowers the volume. This
can make your first words quieter when you start speaking or take a turn. Some
other speech can still be audible.

The app copies the enrollment profile into an owner-only disposable snapshot and
unlinks it as soon as helper enrollment is ready, before live microphone PCM is
sent. Normal startup failures also clean it up; a forced process termination
during enrollment can leave the owner-only temporary file behind.

## Preview voice isolation

After completing the local setup above, select your input under **Your microphone**
and open **Test microphone**. **Noise reduction** is the default preview mode.
Changing **Preview mode** applies only to the test clip.

1. Set **Preview mode** to **Keep my voice**.
2. Select **Record 8-second sample** and speak while someone else talks nearby.
3. When the comparison is ready, play **Original** and **Voice isolated** to
   hear both versions of the same clip. Preparing **Voice isolated** can take
   about as long as the sample.

OpenKrisp processes the sample on your device and discards it when you close the
test. **Voice isolated** uses the live route’s speaker-isolation stage before
applying the test’s noise reduction. Live calls can also use acoustic echo
cancellation.

## Reproducible benchmark

The benchmark is developer evidence, not an end-user quality promise. It uses
the official [LibriSpeech dev-clean](https://www.openslr.org/12/) archive
(`dev-clean.tar.gz`, MD5 `42e2234ba48799c1f50f24a7926300a1`) and writes all
downloads, decoded clips, WAV profiles, raw buffers, and reports outside the
repository at `work/runtime/voice-smoke/`.

It selects distinct enrollment and evaluation utterances for speakers 2277 and
2035, makes the same equal-level mixture for both target directions, checks pure
speech and overlap, and reports alignment/latency, warm steady-state RTF, target
retention, interferer attenuation, target/interferer-ratio improvement, and
SI-SDR. The latter four are reference-based diagnostic proxies, not MOS or an
absolute measure of call quality. In particular, lower SI-SDR can reflect target
waveform distortion or loss as well as remaining interference.

From the repository root:

```sh
export OPENKRISP_VOXLOCK_PYTHON="/absolute/path/to/voxlock-venv/bin/python"
"$OPENKRISP_VOXLOCK_PYTHON" scripts/run-voxlock-benchmark.py --driver graph
```

`--driver graph` is the default and measures the full production graph
(DFN + VoxLock). Use `--driver stage` only to isolate the VoxLock stage; reports
record which path was measured. `--prepare-only` stages and documents inputs
without invoking Rust; `--no-download` only prevents downloading the OpenSLR
corpus (Cargo can still build the ignored driver). The
native driver is intentionally an ignored test and receives absolute raw f32le
48 kHz mono input/output paths and the absolute profile path through the three
variables above. Inspect `benchmark/graph/` or `benchmark/stage/` for the
manifest, results, reports, and before/after WAVs before drawing any conclusion.
The benchmark additionally requires `ffmpeg` to decode the official FLAC corpus.

The runner fails unless both target directions retain target speech on the pure
and overlap cases, attenuate the overlap interferer, improve the target/interferer
ratio, suppress the bystander-only full-clip RMS by at least 6 dB, and complete
below RTF 1. The bystander-only RMS requirement is a waveform-level measurement,
separate from projected speech metrics, so residual noise or distortion cannot
hide behind a low projection. The exact measured gates are written into the
report. Hardware, driver path, sample rate, model build, and profile affect
results, so a result on one machine does not generalize to all calls or speakers.
