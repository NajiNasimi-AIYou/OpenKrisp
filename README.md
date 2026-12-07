<img src="apps/desktop/src-tauri/icons/128x128@2x.png" alt="OpenKrisp app icon" width="128" height="128">

# OpenKrisp

Reduce background noise on both sides of a call.

OpenKrisp cleans your microphone and incoming call audio on your computer. Choose
your devices, turn on noise reduction, and select OpenKrisp in your call app.

- **Your microphone:** reduce the background noise other people hear from you.
- **Your speakers:** reduce background noise in the voices you hear on a call.
- **Local processing:** OpenKrisp processes audio on your device without uploading
  it to a cloud service.
- **Independent controls:** use either side on its own or turn on both.
- **Five languages:** English, Spanish, Brazilian Portuguese, French, and German.
  Follow your system language or choose one in the app header.

**Experimental beta for macOS and Linux.** Device compatibility and real-call
quality are still being tested. Start with headphones; speakerphone use has not
yet been validated.

## Get OpenKrisp

Check [Releases](https://github.com/OpenKrisp/OpenKrisp/releases) for available
installers and the validation notes for each version. The source repository and
published release downloads are public.

The beta targets these platforms:

| Platform | Package | Installation guide |
| --- | --- | --- |
| macOS 11 or later on Apple Silicon | `.pkg`, including both virtual audio devices | [macOS setup](docs/COMMUNITY_RELEASE.md#installing-on-macos) |
| Debian 12 or Ubuntu 24.04 on x86-64 | `.deb` | [Linux setup](packaging/linux/INSTALL.md) |
| Fedora 44 on x86-64 | `.rpm` | [Linux setup](packaging/linux/INSTALL.md) |

The macOS beta installer is unsigned and the app is not notarized by Apple;
the installation guide explains the first-launch prompts. Linux release packages
are still awaiting validation and require an active PipeWire session. Windows
and Intel Mac installers are not provided.

## Set up your first call

Install OpenKrisp using the guide for your platform, then open the app. On macOS,
allow microphone access when prompted. You can set up either panel independently.

### Clean your microphone

1. Under **Your microphone**, choose the microphone you normally use.
2. Select **Turn on OpenKrisp** and wait for it to finish starting.
3. In your call app's audio settings, select **OpenKrisp Microphone** as the
   microphone or input device.

### Clean incoming voices

1. Under **Your speakers**, use **Play through** to choose your headphones.
2. Select **Turn on OpenKrisp** and wait for it to finish starting.
3. In your call app's audio settings, select **OpenKrisp Speaker** as the speaker
   or output device.

On Linux, the OpenKrisp devices appear in your call app after you turn on the
matching panel. If they are missing from the list, reopen the call app's audio
settings or restart the call app.

Keep OpenKrisp running during the call. It remembers your device choices, but
reopening the app does not start audio automatically.

## Everyday use

- **To stop processing:** switch your call app back to your usual microphone and
  headphones, then select **Turn off OpenKrisp** in the matching panel. Switching
  back first keeps the call from losing its audio input or output.
- **To change devices:** turn off the matching panel, choose the new device,
  then turn it on again.
- **For music:** select your usual headphones or speakers directly in the other
  app. OpenKrisp's noise reduction is designed for speech.
- **To keep it out of the way:** close the window. Audio keeps running; use the
  menu bar or system tray icon to show OpenKrisp again. Choose **Quit** there to
  exit the app.
- **To record a call locally:** use **Record meeting** below the microphone and
  speaker panels. It shows which of **You** and **Remote** are ready; recording
  either source alone is clearly marked as partial. Select **Stop** when you are
  done and play or delete saved recordings from the local list. Closing the
  window or quitting saves an active recording before OpenKrisp exits; switching
  to your call app does not stop it.

## Experimental voice lock

Voice lock is an opt-in local experiment that can emphasize an enrolled speaker
during overlapping speech. It is off by default and needs a separately installed
local Python runtime, model files, and an authorized short voice profile; the app
does not download any of these automatically. It can leak or suppress speech and
increase latency, so it is not a security or identity-verification feature. See
[experimental voice-lock setup and benchmark limits](docs/VOICE_LOCK.md).

After setup, open **Test microphone** under **Your microphone** and set
**Preview mode** to **Keep my voice**. Select **Record 8-second sample** and
speak while someone else talks nearby. Play **Original** and **Voice isolated**
to compare the same temporary clip before using voice lock on a call.

## Local transcripts (optional)

Transcription is a manual, local action: OpenKrisp never sends a recording to a
service and does not create a transcript automatically. It uses a separately
installed [`whisper.cpp`](https://github.com/ggml-org/whisper.cpp) command-line
tool and its standard multilingual GGML base model. After the [one-time
setup](docs/INSTALLATION.md#local-transcripts-optional), stop a recording, find
its row in the saved-recordings list, select
**Transcript**, then select **Create transcript**. The row retains its source
label (**You**, **Remote**, or both). Once ready, select a timestamped segment
to play only that passage. Transcript creation is opt-in for each recording.

## Local meeting notes (optional)

After a saved recording has a ready transcript, open **Notes** on its row and
select **Generate notes**. OpenKrisp creates a concise **Summary**, **Decisions**,
and **Action items** from that local transcript. Select any item in those sections
to play the matching passage of the recording.

Notes are an opt-in, on-demand action. They require a local
[Ollama](https://ollama.com/) installation and the `qwen2.5:3b` model; see the
[local meeting-notes setup](docs/INSTALLATION.md#local-meeting-notes). OpenKrisp
connects only to its fixed loopback Ollama address, `127.0.0.1:11434`, with
proxies and redirects disabled; it rejects cloud-model selections and remote
model markers. Transcript text is therefore sent only to the Ollama process
listening at that address, and never to an endpoint configured by the app.

That loopback port is unauthenticated, however, and OpenKrisp cannot attest to
which process owns it or to that process's own network behavior. Treat the
local Ollama instance as trusted and configure it for local-only operation (for
example, start official Ollama with `OLLAMA_NO_CLOUD=1`); see the installation
guide. OpenKrisp does not itself upload recordings or transcripts, choose a
remote/cloud model, or send action items to a task service.

## Ask a saved meeting (optional)

After a recording has a ready transcript, open **Ask** in its row, enter a
question, and select **Ask question**. OpenKrisp produces an extractive answer
only from that saved transcript and includes timestamped source citations. If
the transcript does not contain enough evidence, it says so instead of guessing.
Questions and answers are not saved to the recording.

This uses the same local Ollama setup as meeting notes; see
[local meeting-notes setup](docs/INSTALLATION.md#local-meeting-notes).

## Meeting Insights

After a saved recording has a ready transcript, select **Insights** in its row.
OpenKrisp estimates talk time and share of transcribed talk time for **You** and
the combined **Remote** track. It counts overlapping passages on the same track
once, counts simultaneous speech toward both tracks, and excludes silence. A
missing track is shown as unavailable. Select a timestamp to play its passage.

Insights are calculated locally from the saved transcript and require no online
service or additional model.

## Need help?

Open **Help** in OpenKrisp for connection instructions and **Refresh devices**.

| Problem | What to try |
| --- | --- |
| Your microphone or headphones are missing | Reconnect the device, then select **Help → Refresh devices**. On macOS, check that OpenKrisp has microphone permission. |
| Your call app cannot find the OpenKrisp devices | On macOS, follow the installer and restart instructions. On Linux, turn on the matching panel first and check the PipeWire setup in the installation guide. |
| You cannot hear the call | Check **Play through**, make sure **Your speakers** is on, and confirm the call app is using **OpenKrisp Speaker**. |
| Other people cannot hear you | Check the microphone selected in OpenKrisp, make sure **Your microphone** is on, and confirm the call app is using **OpenKrisp Microphone**. |
| You hear echo | Use headphones while speakerphone support is being validated. |

If the problem persists, select **Help → Copy support details** and include the
report in an [issue](https://github.com/OpenKrisp/OpenKrisp/issues), along with your
OpenKrisp version, operating system, and steps to reproduce it. The support report
contains technical status without recordings or device names.

Updater-enabled releases check for new versions and download them automatically
from this repository's public releases. Updates install and restart after a 30-second
countdown when both audio routes are off; choose **Later** to postpone. See
[automatic updates](docs/AUTOMATIC_UPDATES.md).
Older versions require one manual upgrade. For removal, follow the
[macOS guide](docs/COMMUNITY_RELEASE.md#installing-on-macos) or
[Linux guide](packaging/linux/INSTALL.md#update-or-remove).

## Development

To build from source or contribute, start with [CONTRIBUTING.md](CONTRIBUTING.md).
It covers prerequisites, build commands, checks, and links to the architecture,
roadmap, and other developer documentation.

## License

OpenKrisp is fully open source under the [GNU General Public License v3.0](LICENSE)
(`GPL-3.0-only`). You can use, inspect, modify, and redistribute it, including for
commercial purposes, under the license's terms. Distributed covered modifications
must preserve GPLv3 licensing and corresponding source access for recipients.

Third-party components retain their own licenses; see [NOTICE](NOTICE) and
[licensing details](docs/LICENSING.md). Earlier beta installers predate the GPLv3
transition and retain their bundled terms; the current source uses GPLv3.
