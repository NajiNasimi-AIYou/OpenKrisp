use audio_engine::{EngineCommand, MicTestAction, MicTestStatus};
use audio_protocol::{DenoiseSettings, DeviceInventory, EngineSnapshot, RouteId};
use serde::{Deserialize, Serialize};
use tauri::State;

use crate::{
    api_error::ApiError,
    dto::{RouteAcceptedDto, SetRouteBypassRequest, StartRouteRequest, UpdateRouteSettingsRequest},
    meeting::{self, InferenceProvider, MeetingStatus, StartRequest},
    settings_writer::{SaveSettingsRequest, SettingsSnapshot},
    state::AppState,
};

/// Deliberately contains no key material. Cloud credentials only cross from Keychain into the
/// private native worker after an explicit renderer selection and consent assertion.
#[derive(Deserialize)]
#[serde(tag = "provider", rename_all = "camelCase")]
pub(crate) enum InferenceSelection {
    Ollama,
    OpenAi { transcript_consent: bool },
}

fn provider_for(
    selection: Option<InferenceSelection>,
) -> Result<InferenceProvider, crate::meeting::AskError> {
    match selection.unwrap_or(InferenceSelection::Ollama) {
        InferenceSelection::Ollama => Ok(InferenceProvider::Ollama),
        InferenceSelection::OpenAi {
            transcript_consent: false,
        } => Err(crate::meeting::AskError::from(
            crate::meeting::NotesError::OpenAiConsentRequired,
        )),
        InferenceSelection::OpenAi {
            transcript_consent: true,
        } => meeting::openai_key()
            .map(|api_key| InferenceProvider::OpenAi { api_key })
            .map_err(crate::meeting::AskError::from),
    }
}

fn provider_for_notes(
    selection: Option<InferenceSelection>,
) -> Result<InferenceProvider, crate::meeting::NotesError> {
    match selection.unwrap_or(InferenceSelection::Ollama) {
        InferenceSelection::Ollama => Ok(InferenceProvider::Ollama),
        InferenceSelection::OpenAi {
            transcript_consent: false,
        } => Err(crate::meeting::NotesError::OpenAiConsentRequired),
        InferenceSelection::OpenAi {
            transcript_consent: true,
        } => meeting::openai_key().map(|api_key| InferenceProvider::OpenAi { api_key }),
    }
}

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
    selection: Option<InferenceSelection>,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingAnswer, crate::meeting::AskError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let provider = provider_for(selection)?;
        meeting.ask(&id, &question, provider)
    })
    .await
    .map_err(|_| crate::meeting::AskError::processing_failed())?
}

#[tauri::command]
pub async fn start_meeting_notes(
    id: String,
    selection: Option<InferenceSelection>,
    state: State<'_, AppState>,
) -> Result<crate::meeting::MeetingNotes, ApiError> {
    let meeting = state.meeting.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let provider = match provider_for_notes(selection) {
            Ok(provider) => provider,
            Err(error) => return Ok(crate::meeting::MeetingNotes::failed(error)),
        };
        meeting.start_notes(&id, provider)
    })
    .await
    .map_err(|error| ApiError::internal(format!("Notes task failed: {error}")))?
    .map_err(|error| ApiError::invalid_configuration(format!("Could not start notes: {error}")))
}

#[tauri::command]
pub async fn get_meeting_inference_status() -> Result<crate::meeting::InferenceStatus, ApiError> {
    tauri::async_runtime::spawn_blocking(meeting::inference_status)
        .await
        .map_err(|_| ApiError::internal("Inference settings task failed."))?
        .map_err(ApiError::invalid_configuration)
}

#[tauri::command]
pub async fn set_meeting_openai_key(
    api_key: String,
) -> Result<crate::meeting::InferenceStatus, ApiError> {
    tauri::async_runtime::spawn_blocking(move || meeting::set_openai_key(api_key))
        .await
        .map_err(|_| ApiError::internal("Inference settings task failed."))?
        .map_err(ApiError::invalid_configuration)
}

#[tauri::command]
pub async fn delete_meeting_openai_key() -> Result<crate::meeting::InferenceStatus, ApiError> {
    tauri::async_runtime::spawn_blocking(meeting::delete_openai_key)
        .await
        .map_err(|_| ApiError::internal("Inference settings task failed."))?
        .map_err(ApiError::invalid_configuration)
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

    #[test]
    fn cloud_selection_rejects_missing_consent_before_keychain_access() {
        assert!(matches!(
            provider_for_notes(Some(InferenceSelection::OpenAi {
                transcript_consent: false,
            })),
            Err(crate::meeting::NotesError::OpenAiConsentRequired)
        ));
    }

    #[test]
    fn notes_provider_gate_is_a_serialized_terminal_notes_response() {
        let value = serde_json::to_value(crate::meeting::MeetingNotes::failed(
            crate::meeting::NotesError::OpenAiConsentRequired,
        ))
        .expect("notes gate response serializes");
        assert_eq!(value["state"], "failed");
        assert_eq!(value["error"], "openAiConsentRequired");
        assert_eq!(value["summary"], serde_json::json!([]));
        assert_eq!(value["decisions"], serde_json::json!([]));
        assert_eq!(value["actionItems"], serde_json::json!([]));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn linux_reports_cloud_inference_as_unavailable_without_a_key() {
        let status = crate::meeting::inference_status().expect("Linux status");
        assert!(!status.open_ai_available);
        assert!(!status.open_ai_key_configured);
    }
}
