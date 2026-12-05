//! Opt-in native test build. No fixture commands, state, or switches exist in default builds.
use crate::{
    config_store::ConfigStore,
    meeting::MeetingService,
    state::{AppState, EngineControl},
};
use audio_engine::{
    EngineCommand, EngineError, MicTestPhase, RecordingFixture, RecordingFixtureWriter,
};
use audio_protocol::{DenoiseSettings, EngineSnapshot, PipelineState, RouteSnapshot};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tauri::{
    App, AppHandle, Manager, Runtime, Webview,
    webview::{PageLoadEvent, PageLoadPayload},
};

fn options() -> Option<(bool, PathBuf)> {
    let mut args = std::env::args().skip(1);
    let mode = args.next()?;
    if !matches!(mode.as_str(), "--smoke-fixture" | "--smoke-startup") {
        return None;
    }
    let directory = PathBuf::from(args.next().expect("smoke output directory"));
    assert!(
        directory.is_absolute() && directory.is_dir(),
        "use an existing private smoke directory"
    );
    Some((mode == "--smoke-fixture", directory))
}
pub(crate) fn settings_path() -> Option<PathBuf> {
    options().map(|(_, directory)| directory.join("settings.json"))
}
/// Smoke sessions must never discover or recover the user's recording library.
pub(crate) fn meeting_root() -> Option<PathBuf> {
    options().map(|(_, directory)| directory.join("meetings"))
}
#[derive(Default)]
struct SmokeState {
    pages: AtomicUsize,
    failed: AtomicBool,
    evidence: Mutex<Vec<&'static str>>,
    recording_writers: Mutex<Option<[RecordingFixtureWriter; 2]>>,
}
struct FixtureEngine(Mutex<EngineSnapshot>);
impl EngineControl for FixtureEngine {
    fn snapshot(&self) -> EngineSnapshot {
        self.0.lock().unwrap().clone()
    }
    fn try_send(&self, command: EngineCommand) -> Result<(), EngineError> {
        let mut snapshot = self.0.lock().unwrap();
        match command {
            EngineCommand::StartRoute(config) => {
                snapshot.routes.retain(|route| route.config.id != config.id);
                snapshot
                    .routes
                    .push(RouteSnapshot::pending(config, PipelineState::Running));
            }
            EngineCommand::StopRoute(id) => {
                if let Some(route) = snapshot
                    .routes
                    .iter_mut()
                    .find(|route| route.config.id == id)
                {
                    route.state = PipelineState::Stopped;
                }
            }
            _ => {}
        }
        snapshot.revision += 1;
        Ok(())
    }
}
pub(crate) fn validate_resource<R: Runtime>(
    app: &App<R>,
    model: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if options().is_some() {
        denoise_dfn::ModelAsset::load(model)?;
        app.manage(SmokeState::default());
        record(app.handle(), "packaged_model_integrity");
    }
    Ok(())
}
pub(crate) fn install_fixture_state<R: Runtime>(app: &App<R>, path: &Path) -> bool {
    if options().is_some_and(|(fixture, _)| fixture) {
        let (taps, writers) = RecordingFixture::pair([48_000, 44_100], [1, 1])
            .expect("smoke recording fixture routes");
        let meeting = MeetingService::new(
            meeting_root().expect("smoke meeting root"),
            taps.recording_sources(),
        )
        .expect("smoke recording store");
        *app.state::<SmokeState>().recording_writers.lock().unwrap() = Some(writers);
        app.manage(AppState::for_test_with_meeting(
            Arc::new(FixtureEngine(Mutex::new(EngineSnapshot::default()))),
            ConfigStore::open(path.to_owned()),
            meeting,
        ));
        true
    } else {
        false
    }
}
fn record<R: Runtime>(app: &AppHandle<R>, evidence: &'static str) {
    app.state::<SmokeState>()
        .evidence
        .lock()
        .unwrap()
        .push(evidence);
}

pub(crate) fn page_loaded<R: Runtime>(webview: &Webview<R>, payload: &PageLoadPayload<'_>) {
    let Some((fixture, _)) = options() else {
        return;
    };
    if payload.event() != PageLoadEvent::Finished {
        return;
    }
    let page = webview
        .app_handle()
        .state::<SmokeState>()
        .pages
        .fetch_add(1, Ordering::AcqRel);
    // Calls cross the actual JavaScript -> Tauri IPC boundary in the real native WebView.
    let starts = if fixture && page == 0 {
        start_script()
    } else {
        String::new()
    };
    let revision = page + 1;
    // Linux must use the service's loopback descriptor because WebKitGTK media cannot consume
    // `asset:` directly. macOS keeps exercising the regular scoped asset path.
    let expects_loopback = cfg!(target_os = "linux");
    let script = format!(
        r#"(async () => {{
        const invoke = window.__TAURI_INTERNALS__.invoke;
        // Intentionally exclude currentSrc, which can contain the loopback bearer token.
        const mediaFailure = (audio) => {{
            const scheme = audio.currentSrc ? new URL(audio.currentSrc).protocol : 'none';
            return `media error=${{audio.error?.code ?? 'none'}} ready=${{audio.readyState}} network=${{audio.networkState}} scheme=${{scheme}}`;
        }};
        // Failure-only state: retain platform-relevant media observations without exposing the
        // loopback URL, whose query includes an ephemeral bearer token.
        const mediaState = (audio) => {{
            const playedEnd = audio.played.length ? audio.played.end(audio.played.length - 1) : 0;
            const seekableEnd = audio.seekable.length ? audio.seekable.end(audio.seekable.length - 1) : 0;
            return `${{mediaFailure(audio)}} paused=${{audio.paused}} ended=${{audio.ended}} current=${{audio.currentTime.toFixed(3)}} played=${{audio.played.length}}/${{playedEnd.toFixed(3)}} seekable=${{audio.seekable.length}}/${{seekableEnd.toFixed(3)}} uiError=${{document.querySelector('.meeting-error') ? 'present' : 'none'}}`;
        }};
        {starts}
        const micTest = await invoke('get_mic_test_status');
        if (!micTest || !micTest.phase) throw Error('mic test IPC unavailable');
        let meeting = await invoke('get_meeting_recording_status');
        if (!meeting || typeof meeting.youAvailable !== 'boolean') throw Error('meeting IPC unavailable');
        if ({fixture} && {page} === 0) {{
            meeting = await invoke('start_meeting_recording', {{you:true, remote:true}});
            if (meeting.phase !== 'recording') throw Error('meeting did not start');
        }}
        const snapshot = await invoke('get_engine_snapshot');
        if ({fixture} && snapshot.routes.filter(r => r.state === 'running').length !== 2) throw Error('routes not preserved');
        window.dispatchEvent(new Event('focus'));
        const deadline = Date.now() + 10000;
        while (true) {{
            const microphone = document.querySelector('[aria-labelledby="microphone-title"] .status');
            const incoming = document.querySelector('[aria-labelledby="speakers-title"] .status');
            const rendered = {fixture} ? microphone?.classList.contains('on') && incoming?.classList.contains('on')
                : microphone && document.querySelector('.help-action[aria-labelledby="refresh-title"] button:not(:disabled)');
            if (rendered) break;
            if (Date.now() > deadline) throw Error('frontend did not reconcile native state');
            await new Promise(resolve => setTimeout(resolve, 25));
        }}
        const settings = await invoke('get_settings');
        settings.settings.microphone.inputId = 'smoke:input';
        await invoke('save_settings', {{request:{{settings:settings.settings, revision:{revision}, replaceUnreadable:false}}}});
        if ({fixture} && {page} > 0) try {{
            const historyDeadline = Date.now() + 10000;
            while (!document.querySelector('.meeting-item')) {{
                if (Date.now() > historyDeadline) throw Error('finalized meeting missing after reload');
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            const item = document.querySelector('.meeting-item');
            const play = item.querySelector('.meeting-item-actions button.secondary');
            play.click();
            const audio = document.querySelector('.meeting-recording audio');
            audio.muted = true;
            while (!audio.currentSrc) {{
                if (Date.now() > historyDeadline) throw Error(`native playback source was not assigned: ${{mediaFailure(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            const scheme = new URL(audio.currentSrc).protocol;
            if ({expects_loopback} ? scheme !== 'http:' : scheme !== 'asset:') {{
                throw Error(`unexpected native playback scheme: ${{scheme}}`);
            }}
            while (!(audio.readyState >= 1 && Number.isFinite(audio.duration) && audio.duration > 0)) {{
                if (audio.error) throw Error(mediaFailure(audio));
                if (Date.now() > historyDeadline) throw Error(`native playback audio did not load: ${{mediaFailure(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            let seekableStart = 0;
            let seekableEnd = 0;
            while (true) {{
                if (audio.error) throw Error(mediaFailure(audio));
                if (audio.seekable.length) {{
                    const index = audio.seekable.length - 1;
                    seekableStart = audio.seekable.start(index);
                    seekableEnd = audio.seekable.end(index);
                    if (Number.isFinite(seekableStart) && Number.isFinite(seekableEnd) && seekableEnd - seekableStart >= 1) break;
                }}
                if (Date.now() > historyDeadline) throw Error(`native playback has no usable seekable range: ${{mediaFailure(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            // Let the actual Play control start the media clock before freezing it for a seek.
            const beforePlayback = audio.currentTime;
            while (true) {{
                if (audio.error) throw Error(mediaFailure(audio));
                const playedEnd = audio.played.length ? audio.played.end(audio.played.length - 1) : 0;
                const completedPlayback = audio.ended && audio.played.length > 0 && playedEnd > 0;
                const advancedPlayback = audio.currentTime > beforePlayback && !audio.paused && !audio.seeking;
                if (advancedPlayback || completedPlayback) break;
                if (Date.now() > historyDeadline) throw Error(`native playback did not settle: ${{mediaState(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            audio.pause();
            while (!audio.paused || audio.seeking) {{
                if (Date.now() > historyDeadline) throw Error(`native playback did not pause before seek: ${{mediaFailure(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            const initialTime = audio.currentTime;
            const span = seekableEnd - seekableStart;
            // Use the opposite third of the playable range from the current position. This is
            // deliberately far from zero and guarantees a meaningful, non-no-op transition.
            const target = seekableStart + span * (initialTime <= seekableStart + span / 2 ? 2 / 3 : 1 / 3);
            const seeked = new Promise((resolve, reject) => {{
                const timeout = setTimeout(() => reject(Error(`native playback seek timed out: ${{mediaFailure(audio)}}`)), 3000);
                audio.addEventListener('seeked', () => {{ clearTimeout(timeout); resolve(); }}, {{ once: true }});
            }});
            audio.currentTime = target;
            await seeked;
            while (audio.seeking) {{
                if (Date.now() > historyDeadline) throw Error(`native playback seek did not settle: ${{mediaFailure(audio)}}`);
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            const actualTime = audio.currentTime;
            if (!(Math.abs(actualTime - target) <= 0.1 && Math.abs(actualTime - initialTime) >= 0.2)) {{
                throw Error(`native playback seek missed target: ${{mediaState(audio)}} actual=${{actualTime.toFixed(3)}} target=${{target.toFixed(3)}} initial=${{initialTime.toFixed(3)}} seekableEnd=${{seekableEnd.toFixed(3)}} duration=${{audio.duration.toFixed(3)}}`);
            }}
            const remove = item.querySelector('.meeting-item-actions button.text-button');
            remove.click();
            while (!item.querySelector('.meeting-confirm')) {{
                if (Date.now() > historyDeadline) throw Error('meeting delete confirmation did not render');
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            item.querySelector('.meeting-confirm + button').click();
            while (document.querySelector('.meeting-item')) {{
                if (Date.now() > historyDeadline) throw Error('meeting was not deleted');
                await new Promise(resolve => setTimeout(resolve, 25));
            }}
            const passed = await invoke('get_settings');
            passed.settings.microphone.inputId = 'smoke-playback-ok';
            await invoke('save_settings', {{request:{{settings:passed.settings, revision:3, replaceUnreadable:false}}}});
        }} catch (error) {{
            const failed = await invoke('get_settings');
            failed.settings.microphone.inputId = `smoke-playback-failed:${{String(error).slice(0, 120)}}`;
            await invoke('save_settings', {{request:{{settings:failed.settings, revision:3, replaceUnreadable:false}}}});
        }}
    }})();"#
    );
    webview
        .eval(&script)
        .expect("native webview evaluates smoke script");
}

fn start_script() -> String {
    ["smoke-microphone", "smoke-incoming"].into_iter().enumerate().map(|(index, id)| {
        format!(r#"await invoke('start_route', {{request:{{routeId:'{id}',sourceDeviceId:'smoke:input',sourceKind:'{}',destinationDeviceId:'smoke:output',destinationKind:'physical_output',mode:'{}',targetLatencyMs:40,denoise:{{enabled:true,attenuationLimitDb:null,postFilterEnabled:false}},echoCancellation:false}}}});"#,
            if index == 0 { "physical_input" } else { "system_loopback" }, if index == 0 { "speech_denoise" } else { "aligned_bypass" })
    }).collect()
}
#[track_caller]
fn wait_until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < deadline, "native smoke phase timed out");
        thread::sleep(Duration::from_millis(10));
    }
}
fn on_main<R: Runtime>(app: &AppHandle<R>, action: impl FnOnce(&AppHandle<R>) + Send + 'static) {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let handle = app.clone();
    app.run_on_main_thread(move || {
        action(&handle);
        tx.send(()).unwrap();
    })
    .unwrap();
    rx.recv_timeout(Duration::from_secs(15)).unwrap();
}
pub(crate) fn exercise<R: Runtime>(app: &AppHandle<R>) {
    let Some((fixture, _)) = options() else {
        return;
    };
    let app = app.clone();
    thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wait_until(|| app.state::<AppState>().settings_writer.snapshot().revision == 1);
            record(&app, "native_webview_ipc");
            record(&app, "native_webview_mic_test_status_ipc");
            record(&app, "native_webview_meeting_status_ipc");
            record(&app, "frontend_renders_native_state");
            if fixture {
                wait_until(|| meeting_phase(&app) == "recording");
                feed_recording_fixture(&app);
                record(
                    &app,
                    "fixture_meeting_recording_started_with_synthetic_audio",
                );
                // An empty device identifier is rejected before CPAL enumerates or opens a
                // device. This establishes a non-idle private session without recording from
                // hardware, so the close handler's discard is observable end-to-end.
                app.state::<AppState>().mic_test.start(
                    String::new(),
                    String::new(),
                    DenoiseSettings::default(),
                );
                wait_until(|| {
                    app.state::<AppState>().mic_test.status().phase == MicTestPhase::Error
                });
                record(&app, "fixture_mic_test_reaches_error_without_capture");
            }
            let window = app.get_webview_window("main").unwrap();
            on_main(&app, |app| {
                app.get_webview_window("main").unwrap().close().unwrap()
            });
            wait_until(|| !window.is_visible().unwrap());
            record(&app, "close_hides_window");
            if fixture {
                wait_until(|| meeting_phase(&app) == "idle");
                let recordings = app.state::<AppState>().meeting.list().unwrap();
                assert_eq!(recordings.len(), 1);
                record(&app, "close_saves_meeting_recording");
            }
            assert_eq!(
                app.state::<AppState>().mic_test.status().phase,
                MicTestPhase::Idle,
                "closing the webview discards any private microphone test"
            );
            record(&app, "close_discards_mic_test");
            if fixture {
                assert_eq!(
                    app.state::<AppState>()
                        .engine
                        .snapshot()
                        .routes
                        .iter()
                        .filter(|r| r.state == PipelineState::Running)
                        .count(),
                    2
                );
                record(&app, "hidden_routes_preserved");
            }
            on_main(&app, |app| crate::tray::dispatch_menu(app, "show"));
            wait_until(|| window.is_visible().unwrap());
            record(&app, "tray_show_restores_window");
            #[cfg(target_os = "macos")]
            if fixture {
                let recordings = app.state::<AppState>().meeting.list().unwrap();
                let source = app
                    .state::<AppState>()
                    .meeting
                    .playback_source(&recordings[0].id)
                    .expect("fixture playback descriptor opens after window restore");
                let crate::meeting::PlaybackSource::File { path } = source;
                // The packaged smoke library is deliberately a temporary directory, not the
                // production $APPLOCALDATA scope. macOS exercises the ordinary scoped asset
                // path after close/save completes; Linux uses the service-provided loopback URL.
                app.asset_protocol_scope()
                    .allow_file(path)
                    .expect("fixture playback is in the smoke-only asset scope");
            }
            on_main(&app, |app| {
                app.get_webview_window("main")
                    .unwrap()
                    .eval("window.location.reload()")
                    .unwrap()
            });
            wait_until(|| app.state::<AppState>().settings_writer.snapshot().revision >= 2);
            record(&app, "reload_reconciles_native_state");
            if fixture {
                wait_until(|| app.state::<AppState>().settings_writer.snapshot().revision == 3);
                let settings = app.state::<AppState>().settings_writer.snapshot();
                assert_eq!(settings.settings.microphone.input_id, "smoke-playback-ok");
                assert!(app.state::<AppState>().meeting.list().unwrap().is_empty());
                record(&app, "webview_audio_playback_seek_and_delete");
            }
            on_main(&app, |app| crate::tray::dispatch_menu(app, "quit"));
        }));
        if result.is_err() {
            app.state::<SmokeState>()
                .failed
                .store(true, Ordering::Release);
            app.exit(1);
        }
    });
}

fn feed_recording_fixture<R: Runtime>(app: &AppHandle<R>) {
    let smoke = app.state::<SmokeState>();
    let mut writers = smoke.recording_writers.lock().unwrap();
    let writers = writers.as_mut().expect("fixture writers remain available");
    // At 5 ms cadence this makes a 1.6 s real-time recording. It leaves enough playable
    // interior range for the native browser seek probe without relying on sub-frame timing.
    for step in 0..320 {
        let now = audio_engine::NativeAudioTaps::default()
            .recording_sources()
            .now_ns();
        // The fixture samples are post-processing synthetic audio, never microphone input.
        let you = tone(440.0, 48_000, step * 240, 240);
        let remote = tone(880.0, 44_100, step * 221, 221);
        writers[0].submit(&you, now, now).expect("smoke you submit");
        writers[1]
            .submit(&remote, now, now)
            .expect("smoke remote submit");
        thread::sleep(Duration::from_millis(5));
    }
}

fn meeting_phase<R: Runtime>(app: &AppHandle<R>) -> String {
    serde_json::to_value(app.state::<AppState>().meeting.status())
        .expect("meeting status serializes")
        .get("phase")
        .and_then(serde_json::Value::as_str)
        .expect("meeting status phase")
        .to_owned()
}

fn tone(frequency: f64, rate: u32, first: usize, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|offset| {
            (0.5 * (2.0 * std::f64::consts::PI * frequency * (first + offset) as f64
                / f64::from(rate))
            .sin()) as f32
        })
        .collect()
}
pub(crate) fn after_shutdown<R: Runtime>(app: &AppHandle<R>) {
    let Some((fixture, directory)) = options() else {
        return;
    };
    let state = app.state::<AppState>();
    let settings = state.settings_writer.snapshot();
    assert!(state.shutdown_finished.load(Ordering::Acquire));
    // Fixture mode performs a third settings write solely to return the asynchronous WebView
    // playback/delete result to the native harness; ordinary startup smoke still ends at two.
    let expected_revision = if fixture { 3 } else { 2 };
    let passed = settings.saved_revision == expected_revision
        && !app.state::<SmokeState>().failed.load(Ordering::Acquire);
    record(app, "quit_flushes_settings_and_finishes_shutdown");
    let report = serde_json::json!({"passed":passed,"fixture":fixture,"evidence":*app.state::<SmokeState>().evidence.lock().unwrap(),"savedRevision":settings.saved_revision,"shutdownFinished":true});
    std::fs::write(
        directory.join("report.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
}
