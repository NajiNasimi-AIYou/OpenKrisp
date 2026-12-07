# Installers and audio dependencies

OpenKrisp's virtual devices are **OpenKrisp Microphone** for outgoing cleaned speech
and **OpenKrisp Speaker** for incoming call playback. macOS uses dedicated builds of
BlackHole; Linux uses a running PipeWire desktop session. Dependency installation
belongs to the OS installer/package manager. The app checks available endpoints at
startup; Linux creates its virtual endpoints when a route starts.

## macOS

Use the combined OpenKrisp `.pkg`. It installs the app in `/Applications` and
`OpenKrispMicrophone.driver` / `OpenKrispSpeaker.driver` in `/Library/Audio/Plug-Ins/HAL`.
There is no Homebrew prerequisite or download at install time. The installer requests
administrator authentication and a restart when installing either driver. It independently
reuses each same-or-newer installed version and repairs a missing driver or executable.
Existing official BlackHole drivers are preserved and are not relabeled or replaced.

After restarting, open OpenKrisp, allow microphone access, select a physical microphone,
and configure both directions:

| Setting | Device |
| --- | --- |
| OpenKrisp microphone input | Your physical microphone |
| OpenKrisp microphone destination | Virtual microphone → OpenKrisp Microphone |
| Calling app microphone | OpenKrisp Microphone |
| Calling app speaker | OpenKrisp Speaker, stereo channels 1–2 |
| OpenKrisp Incoming audio source | OpenKrisp Speaker |
| OpenKrisp Incoming audio output | Your physical headphones or speakers |

Start both OpenKrisp routes; either may start first. For speakers, check that microphone
AEC reports active. Keep general music in incoming bypass. OpenKrisp captures only
OpenKrisp Speaker channels 1–2, without mixing channels 3–16. This is stereo call support,
not surround playback. Do not select an aggregate/multi-output device or send either
OpenKrisp output back into the incoming bus.

Only the two named OpenKrisp devices are supported. Saved selections pointing at old
BlackHole endpoints cannot start: select the new devices in **both** OpenKrisp and your
call app. OpenKrisp saves settings automatically. Missing or unsupported selections never
silently fall back to another bus.

Raw `.app` builds do not install drivers or the uninstaller; use the combined installer.
Stop both routes and quit audio apps before installing; the installer requests a restart
instead of killing the audio server.

To remove the app and its drivers, choose **OpenKrisp → Uninstall OpenKrisp…**.
If you already moved OpenKrisp to Trash, open **Uninstall OpenKrisp** in Applications.
It is included in the installer, so no separate download is needed. Close calling and
audio apps, confirm removal, authorize it with an administrator password, and restart
your Mac afterward. Other drivers and saved settings are preserved. Move the uninstaller
to Trash once cleanup is complete. Deleting OpenKrisp alone still leaves its drivers;
see the [macOS guide](COMMUNITY_RELEASE.md#installing-on-macos) for older installations
without the bundled uninstaller.

The user's [macOS Google Meet check](GOOGLE_MEET_USER_TEST_2026-09-18.md) passed on the
previous setup. It does not validate these newly built drivers. Installation, enumeration
in a call app, upgrade/restart and listening checks for the named drivers remain pending.
Linux hardware/conferencing is untested. Broader AEC, transitions and two-hour criteria
also remain open. See [named-device implementation](VIRTUAL_DEVICE_NAMES.md).

Build a local test installer from the repository root:

```sh
npm ci --prefix apps/desktop
npm run --prefix apps/desktop tauri -- build --debug
python3 scripts/build-macos-installer.py --development \
  --app target/debug/bundle/macos/OpenKrisp.app \
  --output target/debug/bundle/pkg/OpenKrisp-dev.pkg
python3 scripts/verify-installers.py target/debug/bundle/pkg/OpenKrisp-dev.pkg
```

The builder refuses to overwrite an existing output. Build-time downloads are cached under
`target/installer-cache` and checked against committed SHA-256 hashes, including cache hits.
The builder compiles the pinned BlackHole 0.7.1 source into two universal ARM64/x86_64
HAL bundles using Apple's command-line tools. It customizes names, independent bundle/UID/
factory identities, channel counts and icon through build settings without modifying the
upstream C source. The microphone stays stereo; the speaker keeps the existing 16-channel
transport with only channels 1–2 captured. There are no postinstall scripts that modify
other drivers or restart CoreAudio. The original source, license, build script, branding
inputs and provenance are installed under
`/Library/Application Support/OpenKrisp/ThirdParty/BlackHole`.

For Developer ID releases, first sign and notarize the `.app` using Tauri's
[macOS signing procedure](https://v2.tauri.app/distribute/sign/macos/), then replace
`--development` with both `--installer-identity 'Developer ID Installer: …'` and
`--driver-identity 'Developer ID Application: …'`, using the release app path.
The builder verifies the app's trust and signs/verifies each custom driver. Notarize the
resulting combined package with `xcrun notarytool submit ... --wait --keychain-profile ...`,
then `xcrun stapler staple ...`. Official BlackHole signatures do not cover these custom
builds. Development drivers are ad-hoc signed and the outer installer is unsigned;
these artifacts are for local validation only.

For a community beta without an Apple Developer membership, use the explicit
ad-hoc signing configuration and `--community` installer mode described in the
[community release guide](COMMUNITY_RELEASE.md). These builds are not notarized
and macOS may require a per-app security exception. The maintainer confirmed
written permission for the current BlackHole integration on 2026-09-25; see
[licensing scope and status](LICENSING.md). Third-party licenses remain separate.

## Linux

For community downloads, use the [Linux installation guide](../packaging/linux/INSTALL.md).
The [release workflow](RELEASING.md) builds x86-64 DEB on Debian 12 and RPM on
Fedora 44, with package installation checks on Debian 12, Ubuntu 24.04, and Fedora 44.
These new jobs await their first Actions run; desktop audio remains unqualified.

The default Linux outputs are `.deb` and `.rpm`. Install through a package manager that
resolves dependencies:

```sh
# Debian / Ubuntu (replace the filename with the downloaded package)
sudo apt install ./OpenKrisp.deb

# Fedora (replace the filename with the downloaded package)
sudo dnf install ./OpenKrisp.rpm
```

| Component | Debian/Ubuntu dependency | Fedora dependency |
| --- | --- | --- |
| Native audio library | `libpipewire-0.3-0 (>= 0.3.53)` | `pipewire-libs >= 0.3.53` |
| Audio server | `pipewire (>= 0.3.53)` | `pipewire >= 0.3.53` |
| Virtual cable tool | `pipewire-bin` | `pipewire-utils` |
| Device/session management | `wireplumber` | `wireplumber` |
| Calling app compatibility | `pipewire-pulse` | `pipewire-pulseaudio` |

The two versioned RPM requirements use one RPM boolean expression because Tauri 2.11.4's
RPM bundler passes dependency strings through as names. Plain `name >= version` strings
would request a nonexistent literal package name.

Dependencies come from the distribution's repositories and need network access unless
already installed/cached. Existing installations are reused. `dpkg -i` and `rpm -i` alone do
not fetch missing dependencies. The package manager displays any proposed audio-stack
changes; a PulseAudio installation can require migration to PipeWire. OpenKrisp does not
force-remove conflicting packages or restart an active desktop audio session.

Log out and back in after the first installation, then open OpenKrisp. The distribution's
user services must start PipeWire, WirePlumber and PulseAudio compatibility. If services
were previously masked or disabled, repair that session configuration before launching
the app. Restart OpenKrisp after repairing a session: its audio backend is selected at launch.

Start Virtual microphone and choose **OpenKrisp Microphone** in the calling app. The route
owns only the endpoints it creates; Stop/Quit removes those endpoints. System PipeWire
services are shared with other apps and remain running. Start Incoming audio, then select
**OpenKrisp Speaker** as the call app speaker. Its internal PipeWire node IDs are unchanged.
Linux hardware/conferencing remains untested; this naming change does not establish acceptance.

Debian 12 and Ubuntu 24.04 provide the required PipeWire packages; older distributions
with PipeWire below 0.3.53 need an OS upgrade or compatible packages. RPM dependency names
target Fedora. Other distributions, including Arch, currently need a source build and their
equivalent system packages. AppImage is no longer a default output because it cannot install
these system services. Raw `.app`/AppImage/source builds require separate dependency setup.

Build and inspect Linux packages on a Linux host with the Tauri and PipeWire development headers:

```sh
npm run --prefix apps/desktop tauri -- build --debug
python3 scripts/verify-installers.py target/debug/bundle/deb/*.deb target/debug/bundle/rpm/*.rpm
```

Community release builds additionally collect dependency notices and use
`scripts/build-linux-release.py` with the community Linux configuration. The
workflow supplies its validated version and selects the native package format.
The builder preserves the app's full version and adapts package metadata for
Debian/RPM prerelease ordering. See [Releasing](RELEASING.md) for the complete process.

## Local transcripts (optional)

Transcription is a manual, local action. It needs a separately installed
[`whisper.cpp`](https://github.com/ggml-org/whisper.cpp) `whisper-cli` command
and the standard multilingual GGML base model; neither is bundled with
OpenKrisp. After setup, select **Transcript** then **Create transcript** in a
saved recording's row. The row identifies its captured source as **You**,
**Remote**, or both. Select a timestamped transcript segment to play only that
passage. Transcription is opt-in per recording and is offline once setup has
completed.

OpenKrisp's default model location is:

```
<Tauri app_local_data_dir for app.openkrisp.desktop>/models/ggml-base.bin
```

The concrete path is
`~/Library/Application Support/app.openkrisp.desktop/models/ggml-base.bin` on
macOS and
`${XDG_DATA_HOME:-$HOME/.local/share}/app.openkrisp.desktop/models/ggml-base.bin`
on Linux. The download is about 142 MiB; allow a little extra free space while
it is in progress.

### Install `whisper-cli`

On macOS, [Homebrew's `whisper.cpp`
formula](https://formulae.brew.sh/formula/whisper.cpp) installs `whisper-cli`:

```sh
brew install whisper.cpp
```

On Linux, the following Debian/Ubuntu example follows the upstream [CMake
build instructions](https://github.com/ggml-org/whisper.cpp#quick-start). It
builds static project libraries, so the installed `/usr/local/bin/whisper-cli`
does not depend on separately installed `whisper.cpp` shared libraries. Use
equivalent build packages for another distribution.

```sh
sudo apt install build-essential cmake git
git clone --depth 1 https://github.com/ggml-org/whisper.cpp.git
cmake -S whisper.cpp -B whisper.cpp/build -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF
cmake --build whisper.cpp/build -j
sudo cmake --install whisper.cpp/build
```

OpenKrisp searches only `/opt/homebrew/bin`, `/usr/local/bin`, and `/usr/bin`
for a native `whisper-cli`. Confirm the command can start with `whisper-cli -h`.

### Download and verify the model

The commands below download the model from upstream's
[`ggerganov/whisper.cpp`](https://huggingface.co/ggerganov/whisper.cpp)
repository, verify it before it can be used by the app, and then atomically put
it at the default path. The URL is pinned to verified upstream revision
`5359861c739e955e79d9a303bcbc70fb988958b1`; expected SHA-256:
`60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe`.

**macOS**

```sh
MODEL_DIR="$HOME/Library/Application Support/app.openkrisp.desktop/models"
MODEL="$MODEL_DIR/ggml-base.bin"
URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin"
mkdir -p "$MODEL_DIR"
curl --fail --location --proto '=https' --tlsv1.2 --output "$MODEL.tmp" "$URL"
echo "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe  $MODEL.tmp" | shasum -a 256 -c - && mv "$MODEL.tmp" "$MODEL"
```

**Linux**

```sh
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
MODEL_DIR="$DATA_HOME/app.openkrisp.desktop/models"
MODEL="$MODEL_DIR/ggml-base.bin"
URL="https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin"
mkdir -p "$MODEL_DIR"
curl --fail --location --proto '=https' --tlsv1.2 --output "$MODEL.tmp" "$URL"
echo "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe  $MODEL.tmp" | sha256sum -c - && mv "$MODEL.tmp" "$MODEL"
```

### Optional absolute-path overrides

Set `OPENKRISP_WHISPER_CLI` and/or `OPENKRISP_WHISPER_MODEL` to an **absolute
path** before starting OpenKrisp if either file is elsewhere. The variables must
be visible to the OpenKrisp app process, not only to a terminal opened after the
app is already running. Quit the app first. For macOS, this directly launches
the bundle executable used in CI:

```sh
OPENKRISP_WHISPER_CLI=/absolute/path/to/whisper-cli \
OPENKRISP_WHISPER_MODEL=/absolute/path/to/ggml-base.bin \
/Applications/OpenKrisp.app/Contents/MacOS/openkrisp-desktop
```

For an installed Linux package, use `/usr/bin/openkrisp-desktop` in that final
line. Otherwise make the variables part of the desktop-launch environment. The
overrides are optional when the native CLI location and default model path are
used.

## OpenAI for Notes and Ask

On macOS, OpenAI is the primary provider for Notes and Ask. Open OpenKrisp
**Settings** and save your OpenAI API project key in the Meeting AI section.
The app stores the key in macOS Keychain as
`app.openkrisp.desktop.meeting-inference` under the account `openai-api-key`.
Use the same Settings page to replace or remove it.

Create a saved transcript using the local `whisper.cpp` workflow. Then open
**Notes** or **Ask** and confirm the OpenAI request. Notes send saved
transcript text. Ask also sends your question. OpenKrisp sends these
requests to the OpenAI Responses API with response storage disabled. Raw
audio, recording paths, and playback stay on your device. OpenAI API usage is
billed to your project and subject to its
[API data controls](https://developers.openai.com/api/docs/guides/your-data).

Choose **Ollama** for local processing on macOS or Linux. See the local setup
below.

## Local meeting notes

Meeting notes are optional and generated only when you ask for them. First create
a transcript for a saved recording. Then open **Notes** in that recording's row
and select **Ollama** before generating notes. The result has **Summary**,
**Decisions**, and **Action items** sections. Select an item to play the
corresponding recorded passage.

In Ollama mode, OpenKrisp connects only to a server on the same computer at its
fixed loopback address, `127.0.0.1:11434`. Its client disables proxies and
redirects, and rejects cloud-model selections and remote model markers. The app
therefore sends transcript text only to the process listening at that address;
it cannot be configured to use another endpoint.

This is a client-side boundary, not process attestation: the loopback port is
unauthenticated, and OpenKrisp cannot verify which program owns it or whether
that program itself sends data elsewhere. Install and run only an Ollama process
you trust, and configure that process for local-only operation.

### Install Ollama and the default model

Install Ollama by following its upstream instructions for
[macOS](https://github.com/ollama/ollama#macos) or
[Linux](https://github.com/ollama/ollama#linux). Start the Ollama app/service if
it is not already running, then download the default local model once:

```sh
ollama pull qwen2.5:3b
```

For a local-only server, fully quit any existing Ollama app or service and
restart the official Ollama server with `OLLAMA_NO_CLOUD=1` in its environment.
For example, when starting it from a terminal:

```sh
OLLAMA_NO_CLOUD=1 ollama serve
```

The environment is read by the server process, so setting it after Ollama is
already running has no effect; quit and restart Ollama completely. Keep using
the official Ollama setup appropriate to your platform if it starts Ollama as a
service, and ensure that service is restarted with the variable configured. See
the [official Ollama cloud-features configuration guidance](https://docs.ollama.com/faq#how-do-i-disable-ollamas-cloud-features)
for current platform-specific instructions.

The download is about 1.9 GB. The model remains in Ollama's local model store;
consult the upstream [Qwen2.5 model page](https://ollama.com/library/qwen2.5:3b)
for its current size and requirements. After the model is available, quit and
reopen OpenKrisp if it was already running.

### Use another installed local model

`qwen2.5:3b` is the default. To use a different model that is already installed
in your local Ollama instance, set `OPENKRISP_NOTES_MODEL` before starting
OpenKrisp:

```sh
OPENKRISP_NOTES_MODEL=your-installed-model \
/Applications/OpenKrisp.app/Contents/MacOS/openkrisp-desktop
```

For an installed Linux package, use `/usr/bin/openkrisp-desktop` in the last
line. Otherwise make the variable part of the desktop-launch environment. This
variable selects only a model served by local Ollama; it does not configure a
remote provider or an endpoint.

If notes generation says that Ollama is unavailable, start Ollama and confirm
that `ollama list` shows the selected model. If it says the model is missing, run
the `ollama pull` command above (or pull the model named by
`OPENKRISP_NOTES_MODEL`) and try again. The upstream
[Ollama documentation](https://docs.ollama.com/) has additional platform and
service troubleshooting.

## Ask a saved meeting

Question answering uses the same provider options as meeting notes. First create
a transcript for a saved recording. Open **Ask** in that recording's row,
choose your provider, type a question (up to 2,000 characters), then submit it.
The reply uses only evidence from the saved transcript and shows the cited
speaker and timestamp. If the transcript cannot support an answer, OpenKrisp
reports insufficient evidence.

Question answering accepts up to 8,192 transcript segments and 128 KiB of
cumulative UTF-8 transcript text. Separate
prompt and evidence bounds can also reject an unusually complex transcript. If
a saved transcript exceeds a limit, it remains available to read and play; ask
a question about a shorter recording or use the transcript directly instead.

OpenKrisp keeps questions, answers, and citations in the current view. In
Ollama mode it uses the local server at `127.0.0.1:11434` with proxies and
redirects disabled. Use a trusted local-only Ollama server, such as one
restarted with `OLLAMA_NO_CLOUD=1`.

## Verification and remaining acceptance

Automated checks cover corrupted download rejection, fresh/upgrade/repaired driver selection,
combined package contents and restart metadata, and generated DEB/RPM dependency metadata.
The Debian container test installs the audio dependencies from the actual Tauri configuration
using APT; the Fedora test does the same with RPM/DNF. Both check that all four runtime tools
are present:

```sh
python3 -m unittest discover -s scripts/tests -v
docker run --rm -v "$PWD:/workspace:ro" -w /workspace rust:1.98-slim-bookworm \
  bash scripts/test-debian-audio-dependencies.sh
docker run --rm -v "$PWD:/workspace:ro" -w /workspace fedora:44 \
  bash scripts/test-fedora-audio-dependencies.sh
```

The named-driver development package is checked by unpacking it and loading both HAL
plugins together in an isolated process. This verifies their reported names, UIDs, native
channel counts, virtual transport and hidden mirror state without installing them or
contacting the audio server. Both binary architectures, signatures, installer choices and
matching source/build inputs are also checked. This is not installed-device acceptance.

Historical Debian 12/Fedora 44 dependency tests passed in isolated containers. Linux
hardware and conferencing remain untested. Clean OS installation, upgrade/reinstall,
GUI restart behavior and call audio with the new drivers still require the
[hardware acceptance procedure](PHASE_5_HARDWARE_TEST.md).

Package names and upstream behavior were checked against the
[Debian PipeWire packages](https://packages.debian.org/bookworm/pipewire-audio),
[Fedora PipeWire packages](https://packages.fedoraproject.org/pkgs/pipewire/pipewire/),
[Fedora PulseAudio compatibility package](https://packages.fedoraproject.org/pkgs/pipewire/pipewire-pulseaudio/),
and [BlackHole installer source](https://github.com/ExistentialAudio/BlackHole/blob/master/Installer/create_installer.sh).
