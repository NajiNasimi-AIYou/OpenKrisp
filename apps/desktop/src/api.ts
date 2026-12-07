import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

export type PipelineState =
  | "stopped"
  | "starting"
  | "running"
  | "reconfiguring"
  | "recovering"
  | "failed"
  | "stopping";

export type ProcessingMode = "speech_denoise" | "aligned_bypass";

export interface ApiError {
  code: string;
  message: string;
  details: string | null;
  suggestedAction: string | null;
}

export interface DenoiseSettings {
  enabled: boolean;
  attenuationLimitDb: number | null;
  postFilterEnabled: boolean;
}

export type MicTestPhase = "idle" | "preparing" | "recording" | "processing" | "ready" | "playing" | "error";
export type MicTestVersion = "original" | "cleaned";
export interface MicTestStatus {
  phase: MicTestPhase;
  version: MicTestVersion;
  positionMs: number;
  durationMs: number;
  error: string | null;
  /** Present for voice-isolation tests so the UI can verify the native mode it captured. */
  targetSpeakerIsolation?: boolean;
  errorCode?: "voiceIsolationUnavailable" | "voiceIsolationFailed" | "insufficientVoiceAudio";
}

export type MeetingRecordingPhase = "idle" | "recording" | "finalizing" | "error";

export interface MeetingRecordingStatus {
  phase: MeetingRecordingPhase;
  youAvailable: boolean;
  remoteAvailable: boolean;
  you: boolean;
  remote: boolean;
  elapsedMs: number;
  gapCount: number;
  error: string | null;
}

export interface MeetingGap {
  source: "you" | "remote";
  startMs: number;
  endMs: number;
}

export interface MeetingRecordingSummary {
  id: string;
  startedAtMs: number;
  durationMs: number;
  you: boolean;
  remote: boolean;
  incomplete: boolean;
  gaps: MeetingGap[];
  gapCount: number;
  /** Older recordings predate the transcription sidecar. */
  transcriptState?: MeetingTranscriptState;
}

export type MeetingTranscriptState = "notStarted" | "processing" | "ready" | "failed";
export type MeetingTranscriptError = "cliMissing" | "modelMissing" | "processingFailed" | "interrupted" | "transcriptionBusy" | null;
export interface MeetingTranscriptSegment {
  source: "you" | "remote";
  startMs: number;
  endMs: number;
  text: string;
}
export interface MeetingTranscript {
  state: MeetingTranscriptState;
  segments: MeetingTranscriptSegment[];
  error: MeetingTranscriptError;
}

export type MeetingNotesState = "notStarted" | "processing" | "ready" | "failed";
export type MeetingInferenceProvider = "ollama" | "openAi";
export type MeetingInferenceSelection =
  | { provider: "ollama" }
  | { provider: "openAi"; transcriptConsent: boolean };
export interface MeetingInferenceStatus {
  openAiAvailable: boolean;
  openAiKeyConfigured: boolean;
}
export type MeetingNotesError = "transcriptUnavailable" | "transcriptTooLarge" | "serviceUnavailable" | "modelMissing" | "remoteModel" | "processingFailed" | "interrupted" | "notesBusy" | "openAiUnavailable" | "openAiRejected" | "openAiKeyRequired" | "openAiConsentRequired" | "openAiUnsupported" | null;
export interface MeetingNoteItem {
  text: string;
  segmentIndex: number;
  source: "you" | "remote";
  startMs: number;
  endMs: number;
  owner: string | null;
  dueDate: string | null;
}
export interface MeetingNotes {
  state: MeetingNotesState;
  summary: MeetingNoteItem[];
  decisions: MeetingNoteItem[];
  actionItems: MeetingNoteItem[];
  error: MeetingNotesError;
}

export type MeetingAskError = "invalidQuestion" | "transcriptUnavailable" | "transcriptTooLarge" | "serviceUnavailable" | "modelMissing" | "remoteModel" | "processingFailed" | "interrupted" | "busy" | "openAiUnavailable" | "openAiRejected" | "openAiKeyRequired" | "openAiConsentRequired" | "openAiUnsupported";
export interface MeetingAnswerCitation {
  segmentIndex: number;
  source: "you" | "remote";
  startMs: number;
  endMs: number;
  text: string;
}
export type MeetingAskResult =
  | { status: "answered"; answer: string; citations: MeetingAnswerCitation[] }
  | { status: "insufficient"; citations: [] };

/** A native-validated, finalized recording source. Loopback URLs are local-only. */
export type MeetingPlaybackSource =
  | { kind: "file"; path: string }
  | { kind: "loopback"; url: string };
export type MicTestAction = "finish" | "play" | "pause" | "original" | "cleaned" | "discard";

export interface AudioFormat {
  sampleRateHz: number;
  channels: number;
  sampleFormat: string;
  bufferSizeFrames: number | null;
}

export interface AudioDevice {
  kind: "physical" | "virtual" | "aggregate" | "unknown";
  id: string;
  name: string;
  host: string;
  manufacturer: string | null;
  driver: string | null;
  supportsInput: boolean;
  supportsOutput: boolean;
  isDefaultInput: boolean;
  isDefaultOutput: boolean;
  defaultInputFormat: AudioFormat | null;
  defaultOutputFormat: AudioFormat | null;
}

export interface DeviceInventory {
  host: string;
  devices: AudioDevice[];
}

export interface PipelineMetrics {
  inputPeak: number;
  inputRms: number;
  outputPeak: number;
  outputRms: number;
  inferenceLastUs: number;
  inferenceP95Us: number;
  inferenceP99Us: number;
  missedDeadlines: number;
  inputRingFillFrames: number;
  outputRingFillFrames: number;
  inputRingHighWaterFrames: number;
  outputRingLowWaterFrames: number;
  inputOverruns: number;
  outputUnderruns: number;
  discontinuities: number;
  modelResets: number;
  resetLastUs: number;
  resetTotalUs: number;
  driftCorrectionPpm: number;
  degraded: boolean;
  overloadEvents: number;
  skippedInferences: number;
  estimatedLatencyMs: number;
}

export interface ModelInfo {
  id: string;
  sampleRateHz: number;
  channels: number;
  frameSamplesPerChannel: number;
  algorithmicLatencySamples: number;
}

export interface StreamDiagnostics {
  callbacks: number;
  frames: number;
  issues: number;
  terminalIssues: number;
  xruns: number;
  callbackViolations: number;
  lastIssue: string | null;
  lastTerminalIssue: string | null;
}

export interface RouteConfig {
  id: string;
  source: { physicalInput: string } | { systemLoopback: string } | { applicationStream: string };
  destination: { physicalOutput: string } | { virtualMicrophone: string };
  processingMode: ProcessingMode;
  targetLatencyMs: number;
  denoise: DenoiseSettings;
  echoCancellation: boolean;
  /** Experimental local target-speaker isolation; only valid for physical microphone routes. */
  targetSpeakerIsolation: boolean;
}

export interface EchoCancellationSnapshot {
  status: "waiting_reference" | "aligning" | "running" | "invalid_timing" | "native_error" | "overloaded" | "stopped";
  processedFrames: number;
  fallbackFrames: number;
  resets: number;
  nativeErrors: number;
  maxProcessingUs: number;
  missedDeadlines: number;
}

export interface RouteSnapshot {
  config: RouteConfig;
  state: PipelineState;
  bypassed: boolean;
  inputDevice: AudioDevice | null;
  outputDevice: AudioDevice | null;
  inputFormat: AudioFormat | null;
  outputFormat: AudioFormat | null;
  model: ModelInfo | null;
  metrics: PipelineMetrics;
  echoCancellation: EchoCancellationSnapshot | null;
  inputStream: StreamDiagnostics;
  outputStream: StreamDiagnostics;
  modelErrors: number;
  recoveryAttempts: number;
  successfulRecoveries: number;
  uptimeSeconds: number;
  fault: ApiError | null;
}

export interface RoutingSnapshot {
  capabilities: {
    physicalInput: boolean;
    physicalOutput: boolean;
    systemLoopback: boolean;
    virtualMicrophone: boolean;
    virtualSpeaker: boolean;
    requiresExternalDriver: boolean;
    supportsRenderReference: boolean;
  };
  endpoints: PlatformEndpoint[];
  loopbackEndpoints?: PlatformEndpoint[];
}

export interface PlatformEndpoint {
  id: string;
  name: string;
  availability: "ready" | "missing" | "unsupported" | "invalid";
  canCreate: boolean;
  playbackDeviceId: string | null;
  captureDeviceId: string | null;
  ancestry: { recursivePaths: string[]; complete: boolean };
  instructions: string[];
  setupUrl: string;
}

export interface EngineSnapshot {
  revision: number;
  shuttingDown: boolean;
  inventory: DeviceInventory;
  routing: RoutingSnapshot;
  routes: RouteSnapshot[];
  lastFault: ApiError | null;
}

export interface RoutePreferences {
  inputId: string;
  outputId: string;
  destinationKind: "physical_output" | "virtual_microphone";
  mode: ProcessingMode;
  targetLatencyMs: number;
  denoise: DenoiseSettings;
  echoCancellation: boolean;
  targetSpeakerIsolation: boolean;
}

export interface DesktopSettings {
  microphone: RoutePreferences;
  incoming: RoutePreferences;
}

export interface SettingsSnapshot {
  settings: DesktopSettings;
  revision: number;
  savedRevision: number;
  loadWarning: ApiError | null;
  writeError: ApiError | null;
}

export interface SaveSettingsRequest {
  settings: DesktopSettings;
  revision: number;
  replaceUnreadable: boolean;
}

export type EngineEvent = { revision: number } & (
  | { type: "state_changed"; routeId: string; state: PipelineState }
  | { type: "devices_changed" }
  | { type: "metrics"; routeId: string; metrics: PipelineMetrics }
  | { type: "fault"; routeId: string | null; error: ApiError; recoverable: boolean }
);

export interface StartRouteRequest {
  routeId: string;
  sourceDeviceId: string;
  sourceKind?: "physical_input" | "system_loopback";
  destinationDeviceId: string;
  destinationKind?: "physical_output" | "virtual_microphone";
  mode?: ProcessingMode;
  targetLatencyMs: number;
  denoise: DenoiseSettings;
  echoCancellation?: boolean;
  targetSpeakerIsolation?: boolean;
}

const eventTopics = [
  "audio://state-changed",
  "audio://devices-changed",
  "audio://metrics",
  "audio://fault",
] as const;

export const api = {
  listAudioDevices: () => invoke<DeviceInventory>("list_audio_devices"),
  refreshAudioDevices: () => invoke<void>("refresh_audio_devices"),
  startRoute: (request: StartRouteRequest) =>
    invoke<{ routeId: string }>("start_route", { request }),
  stopRoute: (routeId: string) => invoke<void>("stop_route", { routeId }),
  updateRouteSettings: (routeId: string, denoise: DenoiseSettings) =>
    invoke<void>("update_route_settings", { request: { routeId, denoise } }),
  setRouteBypass: (routeId: string, bypassed: boolean) =>
    invoke<void>("set_route_bypass", { request: { routeId, bypassed } }),
  startMicTest: (request: { inputId: string; outputId: string; denoise: DenoiseSettings; targetSpeakerIsolation?: boolean }) =>
    invoke<MicTestStatus>("start_mic_test", request),
  getMicTestStatus: () => invoke<MicTestStatus>("get_mic_test_status"),
  controlMicTest: (action: MicTestAction) => invoke<MicTestStatus>("control_mic_test", { action }),
  getMeetingRecordingStatus: () => invoke<MeetingRecordingStatus>("get_meeting_recording_status"),
  startMeetingRecording: (sources: { you: boolean; remote: boolean }) =>
    invoke<MeetingRecordingStatus>("start_meeting_recording", sources),
  stopMeetingRecording: () => invoke<MeetingRecordingStatus>("stop_meeting_recording"),
  listMeetingRecordings: () => invoke<MeetingRecordingSummary[]>("list_meeting_recordings"),
  deleteMeetingRecording: (id: string) => invoke<void>("delete_meeting_recording", { id }),
  meetingPlaybackSource: (id: string) => invoke<MeetingPlaybackSource>("meeting_playback_source", { id }),
  getMeetingTranscript: (id: string) => invoke<MeetingTranscript>("get_meeting_transcript", { id }),
  startMeetingTranscription: (id: string) => invoke<MeetingTranscript>("start_meeting_transcription", { id }),
  getMeetingNotes: (id: string) => invoke<MeetingNotes>("get_meeting_notes", { id }),
  getMeetingInferenceStatus: () => invoke<MeetingInferenceStatus>("get_meeting_inference_status"),
  setMeetingOpenAiKey: (apiKey: string) => invoke<MeetingInferenceStatus>("set_meeting_openai_key", { apiKey }),
  deleteMeetingOpenAiKey: () => invoke<MeetingInferenceStatus>("delete_meeting_openai_key"),
  startMeetingNotes: (request: { id: string; selection: MeetingInferenceSelection }) => invoke<MeetingNotes>("start_meeting_notes", request),
  askMeeting: (request: { id: string; question: string; selection: MeetingInferenceSelection }) => invoke<MeetingAskResult>("ask_meeting", request),
  getEngineSnapshot: () => invoke<EngineSnapshot>("get_engine_snapshot"),
  getSettings: () => invoke<SettingsSnapshot>("get_settings"),
  saveSettings: (request: SaveSettingsRequest) => invoke<SettingsSnapshot>("save_settings", { request }),
};

export async function subscribeToEngineEvents(
  onEvent: (event: EngineEvent) => void,
): Promise<() => void> {
  const unlisteners: UnlistenFn[] = [];
  try {
    for (const topic of eventTopics) {
      unlisteners.push(await listen<EngineEvent>(topic, ({ payload }) => onEvent(payload)));
    }
  } catch (error) {
    for (const unlisten of unlisteners) {
      unlisten();
    }
    throw error;
  }
  return () => {
    for (const unlisten of unlisteners) {
      unlisten();
    }
  };
}
