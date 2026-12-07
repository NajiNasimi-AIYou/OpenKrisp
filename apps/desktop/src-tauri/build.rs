const COMMANDS: &[&str] = &[
    "set_app_language",
    "list_audio_devices",
    "refresh_audio_devices",
    "start_route",
    "stop_route",
    "update_route_settings",
    "set_route_bypass",
    "start_mic_test",
    "get_mic_test_status",
    "control_mic_test",
    "get_meeting_recording_status",
    "start_meeting_recording",
    "stop_meeting_recording",
    "list_meeting_recordings",
    "start_meeting_transcription",
    "get_meeting_transcript",
    "get_meeting_notes",
    "ask_meeting",
    "start_meeting_notes",
    "get_meeting_inference_status",
    "set_meeting_openai_key",
    "delete_meeting_openai_key",
    "delete_meeting_recording",
    "meeting_playback_source",
    "get_engine_snapshot",
    "get_settings",
    "save_settings",
    "get_update_status",
    "prepare_update",
    "install_update",
];

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").expect("Cargo target OS");
    assert!(
        matches!(target_os.as_str(), "macos" | "linux"),
        "OpenKrisp desktop supports only macOS and Linux."
    );
    let attributes = tauri_build::Attributes::new()
        .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS));
    tauri_build::try_build(attributes)
        .expect("Tauri context and command permissions must generate");
}
