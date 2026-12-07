use audio_engine::{EngineCommand, MicTestAction, MicTestStatus};
use audio_protocol::{DenoiseSettings, DeviceInventory, EngineSnapshot, RouteId};
use serde::Serialize;
use tauri::State;

use crate::{
    api_error::ApiError,
    dto::{RouteAcceptedDto, SetRouteBypassRequest, StartRouteRequest, UpdateRouteSettingsRequest},
    meeting::{MeetingStatus, StartRequest},
    settings_writer::{SaveSettingsRequest, SettingsSnapshot},
    state::AppState,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TranscriptCommandError {
    code: &'static str,
    message: String,
}

impl TranscriptCommandError {
    fn busy() -> Self {
        Self {
            code: "transcriptionBusy",
            message: "Another meeting transcript is already processing.".to_owned(),
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_configuration",
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: "internal",
            message: message.into(),
        }
    }
}

#[tauri::command]
pub fn get_meeting_recording_status(state: State<'_, AppState>) -> MeetingStatus {
    state.meeting.status()
}

#[tauri::command]
pub async fn start_meeting_recording(
    you: bool,
    remote: bool,
    state: State<'_, AppState>,
) -> Result<MeetingStatus, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.start(StartRequest { you, remote }))
        .await
        .map_err(|error| ApiError::internal(format!("Recording task failed: {error}")))?
        .map_err(ApiError::invalid_configuration)
}

#[tauri::command]
pub fn stop_meeting_recording(state: State<'_, AppState>) -> MeetingStatus {
    state.meeting.stop()
}

#[tauri::command]
pub async fn list_meeting_recordings(
    state: State<'_, AppState>,
) -> Result<Vec<crate::meeting::MeetingSummary>, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.list())
        .await
        .map_err(|error| ApiError::internal(format!("Recording task failed: {error}")))?
        .map_err(|error| ApiError::internal(format!("Could not load local recordings: {error}")))
}

#[tauri::command]
pub async fn start_meeting_transcription(
    id: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingTranscript, TranscriptCommandError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.start_transcription(&id))
        .await
        .map_err(|error| {
            TranscriptCommandError::internal(format!("Transcript task failed: {error}"))
        })?
        .map_err(|error| match error {
            crate::meeting::TranscriptStartError::Busy => TranscriptCommandError::busy(),
            crate::meeting::TranscriptStartError::Other(message) => {
                TranscriptCommandError::invalid(message)
            }
        })
}

#[tauri::command]
pub async fn get_meeting_transcript(
    id: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingTranscript, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.transcript(&id))
        .await
        .map_err(|error| ApiError::internal(format!("Transcript task failed: {error}")))?
        .map_err(|error| {
            ApiError::invalid_configuration(format!("Transcript is unavailable: {error}"))
        })
}

#[tauri::command]
pub async fn get_meeting_notes(
    id: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingNotes, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.notes(&id))
        .await
        .map_err(|error| ApiError::internal(format!("Notes task failed: {error}")))?
        .map_err(|error| ApiError::invalid_configuration(format!("Notes are unavailable: {error}")))
}

/// Runs bounded, local question answering against an already-saved transcript. The native
/// service owns transcript reads and model work; the renderer sends only an ID and a question.
#[tauri::command]
pub async fn ask_meeting(
    id: String,
    question: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingAnswer, crate::meeting::AskError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.ask(&id, &question))
        .await
        .map_err(|_| crate::meeting::AskError::processing_failed())?
}

#[tauri::command]
pub async fn start_meeting_notes(
    id: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingNotes, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.start_notes(&id))
        .await
        .map_err(|error| ApiError::internal(format!("Notes task failed: {error}")))?
        .map_err(|error| ApiError::invalid_configuration(format!("Could not start notes: {error}")))
}

#[tauri::command]
pub async fn delete_meeting_recording(
    id: String,
    state: State<'_, AppState>,
) -> Result<(), ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.delete(&id))
        .await
        .map_err(|error| ApiError::internal(format!("Recording task failed: {error}")))?
        .map_err(|error| {
            ApiError::invalid_configuration(format!("Could not delete recording: {error}"))
        })
}

#[tauri::command]
pub async fn meeting_playback_source(
    id: String,
    state: State<'_, AppState>,
) -> Result<crate::meeting::PlaybackSource, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || meeting.playback_source(&id))
        .await
        .map_err(|error| ApiError::internal(format!("Recording task failed: {error}")))?
        .map_err(|error| {
            ApiError::invalid_configuration(format!("Recording is unavailable: {error}"))
        })
}

#[tauri::command]
pub fn list_audio_devices(state: State<'_, AppState>) -> Result<DeviceInventory, ApiError> {
    Ok(state.engine.snapshot().inventory)
}

#[tauri::command]
pub fn refresh_audio_devices(state: State<'_, AppState>) -> Result<(), ApiError> {
    state
        .engine
        .try_send(EngineCommand::RefreshDevices)
        .map_err(ApiError::from)
}

#[tauri::command]
pub fn start_route(
    request: StartRouteRequest,
    state: State<'_, AppState>,
) -> Result<RouteAcceptedDto, ApiError> {
    let config = audio_protocol::RouteConfig::try_from(request)?;
    let route_id = config.id.clone();
    state.start_route(config)?;
    Ok(RouteAcceptedDto { route_id })
}

#[tauri::command]
pub fn stop_route(route_id: String, state: State<'_, AppState>) -> Result<(), ApiError> {
    let route_id = parse_route_id(route_id)?;
    state.stop_route(route_id)
}

#[tauri::command]
pub fn update_route_settings(
    request: UpdateRouteSettingsRequest,
    state: State<'_, AppState>,
) -> Result<(), ApiError> {
    let (route_id, settings) = request.validate()?;
    state
        .engine
        .try_send(EngineCommand::UpdateDenoise { route_id, settings })
        .map_err(ApiError::from)
}

#[tauri::command]
pub fn set_route_bypass(
    request: SetRouteBypassRequest,
    state: State<'_, AppState>,
) -> Result<(), ApiError> {
    let (route_id, bypassed) = request.validate()?;
    state
        .engine
        .try_send(EngineCommand::SetBypass { route_id, bypassed })
        .map_err(ApiError::from)
}

#[tauri::command]
pub fn get_engine_snapshot(state: State<'_, AppState>) -> Result<EngineSnapshot, ApiError> {
    Ok(state.engine.snapshot())
}

/// Starts an isolated, bounded microphone-test session. It never creates or
/// changes a live route, so a call can remain active while this preview runs.
#[tauri::command]
pub fn start_mic_test(
    input_id: String,
    output_id: String,
    denoise: DenoiseSettings,
    target_speaker_isolation: Option<bool>,
    state: State<'_, AppState>,
) -> MicTestStatus {
    state.mic_test.start_with_target_speaker_isolation(
        input_id,
        output_id,
        denoise,
        target_speaker_isolation.unwrap_or(false),
    )
}

#[tauri::command]
pub fn get_mic_test_status(state: State<'_, AppState>) -> MicTestStatus {
    state.mic_test.status()
}

#[tauri::command]
pub fn control_mic_test(action: String, state: State<'_, AppState>) -> MicTestStatus {
    match action.parse::<MicTestAction>() {
        Ok(action) => state.mic_test.control(action),
        Err(error) => state.mic_test.report_error(error),
    }
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<SettingsSnapshot, ApiError> {
    Ok(state.settings_writer.snapshot())
}

#[tauri::command]
pub fn save_settings(
    request: SaveSettingsRequest,
    state: State<'_, AppState>,
) -> Result<SettingsSnapshot, ApiError> {
    state.settings_writer.submit(request)
}

fn parse_route_id(value: String) -> Result<RouteId, ApiError> {
    RouteId::new(value).map_err(|_| ApiError::invalid_configuration("Route identifier is invalid."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcription_busy_uses_the_stable_renderer_code() {
        let value = serde_json::to_value(TranscriptCommandError::busy()).expect("serialize error");
        assert_eq!(value["code"], "transcriptionBusy");
    }
}
