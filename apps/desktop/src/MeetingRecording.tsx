import { convertFileSrc } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type MeetingAskError, type MeetingAskResult, type MeetingInferenceProvider, type MeetingInferenceSelection, type MeetingInferenceStatus, type MeetingNotes, type MeetingNotesError, type MeetingRecordingStatus, type MeetingRecordingSummary, type MeetingTranscript } from "./api";
import { useI18n } from "./i18n";
import { deriveMeetingInsights } from "./meetingInsights";
import type { MessageId } from "./locales/en";

const idleStatus: MeetingRecordingStatus = {
  phase: "idle", youAvailable: false, remoteAvailable: false, you: false, remote: false,
  elapsedMs: 0, gapCount: 0, error: null,
};

const transcriptErrorKey = {
  cliMissing: "meeting.transcriptCliMissing",
  modelMissing: "meeting.transcriptModelMissing",
  processingFailed: "meeting.transcriptProcessingFailed",
  interrupted: "meeting.transcriptInterrupted",
  transcriptionBusy: "meeting.transcriptBusy",
} as const;

const transcriptStateKey = {
  notStarted: "meeting.transcriptStateNotStarted",
  processing: "meeting.transcriptStateProcessing",
  ready: "meeting.transcriptStateReady",
  failed: "meeting.transcriptStateFailed",
} as const;

const notesErrorKey: Record<Exclude<MeetingNotesError, null>, MessageId> = {
  transcriptUnavailable: "meeting.notesTranscriptUnavailable",
  transcriptTooLarge: "meeting.notesTranscriptTooLarge",
  serviceUnavailable: "meeting.notesServiceUnavailable",
  modelMissing: "meeting.notesModelMissing",
  remoteModel: "meeting.notesRemoteModel",
  processingFailed: "meeting.notesProcessingFailed",
  interrupted: "meeting.notesInterrupted",
  notesBusy: "meeting.notesBusy",
  openAiUnavailable: "meeting.openAiUnavailable",
  openAiRejected: "meeting.openAiRejected",
  openAiKeyRequired: "meeting.openAiKeyRequired",
  openAiConsentRequired: "meeting.openAiConsentRequired",
  openAiUnsupported: "meeting.openAiUnsupported",
} as const;

const askErrorKey: Record<MeetingAskError, MessageId> = {
  invalidQuestion: "meeting.askInvalidQuestion",
  transcriptUnavailable: "meeting.askTranscriptUnavailable",
  transcriptTooLarge: "meeting.askTranscriptTooLarge",
  serviceUnavailable: "meeting.askServiceUnavailable",
  modelMissing: "meeting.askModelMissing",
  remoteModel: "meeting.askRemoteModel",
  processingFailed: "meeting.askProcessingFailed",
  interrupted: "meeting.askInterrupted",
  busy: "meeting.askBusy",
  openAiUnavailable: "meeting.openAiUnavailable",
  openAiRejected: "meeting.openAiRejected",
  openAiKeyRequired: "meeting.openAiKeyRequired",
  openAiConsentRequired: "meeting.openAiConsentRequired",
  openAiUnsupported: "meeting.openAiUnsupported",
};

function duration(ms: number) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

function sourceLabel(summary: Pick<MeetingRecordingSummary, "you" | "remote">, t: ReturnType<typeof useI18n>["t"]) {
  if (summary.you && summary.remote) return t("meeting.sourcesBoth");
  return summary.you ? t("meeting.sourceYou") : t("meeting.sourceRemote");
}

export function MeetingRecording({ helpOpen, onOpenMeetingSettings, inferenceSettingsVersion }: { helpOpen: boolean; onOpenMeetingSettings?: () => void; inferenceSettingsVersion?: number }) {
  const { t, language } = useI18n();
  const [status, setStatus] = useState(idleStatus);
  const [you, setYou] = useState(false);
  const [remote, setRemote] = useState(false);
  const [items, setItems] = useState<MeetingRecordingSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [playing, setPlaying] = useState<string | null>(null);
  const [playerMeeting, setPlayerMeeting] = useState<string | null>(null);
  const [activeSegment, setActiveSegment] = useState<string | null>(null);
  const [expandedTranscript, setExpandedTranscript] = useState<string | null>(null);
  const [transcripts, setTranscripts] = useState<Record<string, MeetingTranscript>>({});
  const [expandedNotes, setExpandedNotes] = useState<string | null>(null);
  const [notes, setNotes] = useState<Record<string, MeetingNotes>>({});
  const [expandedAsk, setExpandedAsk] = useState<string | null>(null);
  const [expandedInsights, setExpandedInsights] = useState<string | null>(null);
  const [askQuestion, setAskQuestion] = useState("");
  const [askResult, setAskResult] = useState<MeetingAskResult | null>(null);
  const [askError, setAskError] = useState<MeetingAskError | null>(null);
  const [asking, setAsking] = useState(false);
  const [inferenceStatus, setInferenceStatus] = useState<MeetingInferenceStatus | null>(null);
  const [inferenceLoading, setInferenceLoading] = useState(false);
  const [provider, setProvider] = useState<MeetingInferenceProvider>("openAi");
  const [transcriptConsent, setTranscriptConsent] = useState<{ action: "notes" | "ask"; id: string; question?: string } | null>(null);
  const [providerError, setProviderError] = useState<MeetingAskError | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const audio = useRef<HTMLAudioElement>(null);
  const sequence = useRef(0);
  const refreshing = useRef(false);
  const mounted = useRef(true);
  const existingRecordingIds = useRef(new Set<string>());
  const deletingRecording = useRef<string | null>(null);
  const initializedSources = useRef(false);
  const statusError = useRef(false);
  const playbackRequest = useRef(0);
  const transcriptRequest = useRef<Record<string, number>>({});
  const transcriptLoads = useRef<Record<string, Promise<void> | undefined>>({});
  const notesRequest = useRef<Record<string, number>>({});
  const askRequest = useRef(0);
  const playbackSession = useRef<{ request: number; id: string; startMs: number; endMs: number | null; key: string | null; awaitingSeek: boolean; seekReadyAt: number | null } | null>(null);
  const passageTimer = useRef<number | null>(null);

  const clearPassage = useCallback(() => {
    if (passageTimer.current !== null) window.clearTimeout(passageTimer.current);
    passageTimer.current = null;
    if (playbackSession.current) playbackSession.current.endMs = null;
    setActiveSegment(null);
  }, []);

  const stopAtPassageEnd = useCallback(() => {
    if (audio.current) audio.current.pause();
    clearPassage();
    setPlaying(null);
  }, [clearPassage]);

  const schedulePassageEnd = useCallback(() => {
    const session = playbackSession.current;
    const player = audio.current;
    if (!session || session.endMs === null || !player || player.paused) return;
    if (passageTimer.current !== null) window.clearTimeout(passageTimer.current);
    const checkEnd = () => {
      const currentSession = playbackSession.current;
      const currentPlayer = audio.current;
      if (!currentSession || currentSession !== session || currentSession.endMs === null || !currentPlayer || currentPlayer.paused) return;
      const remainingMs = currentSession.endMs - currentPlayer.currentTime * 1000;
      if (remainingMs <= 0) { stopAtPassageEnd(); return; }
      passageTimer.current = window.setTimeout(checkEnd, Math.max(20, remainingMs / Math.max(currentPlayer.playbackRate, 0.1)));
    };
    checkEnd();
  }, [stopAtPassageEnd]);

  const refresh = useCallback(async (includeHistory = false) => {
    if (refreshing.current) return;
    refreshing.current = true;
    const request = ++sequence.current;
    try {
      const [nextStatus, nextItems] = await Promise.all([
        api.getMeetingRecordingStatus(), includeHistory ? api.listMeetingRecordings() : Promise.resolve<MeetingRecordingSummary[] | null>(null),
      ]);
      if (!mounted.current || request !== sequence.current) return;
      setStatus(nextStatus);
      if (nextItems) { existingRecordingIds.current = new Set(nextItems.map(({ id }) => id)); setItems(nextItems); }
      if (nextStatus.error) { statusError.current = true; setError(nextStatus.error); }
      else if (statusError.current) { statusError.current = false; setError(null); }
      if (nextStatus.phase === "recording" || nextStatus.phase === "finalizing") {
        setYou(nextStatus.you);
        setRemote(nextStatus.remote);
      }
      if (nextStatus.phase !== "recording") {
        if (!initializedSources.current) {
          initializedSources.current = true;
          setYou(nextStatus.youAvailable);
          setRemote(nextStatus.remoteAvailable);
        } else {
          setYou((selected) => selected && nextStatus.youAvailable);
          setRemote((selected) => selected && nextStatus.remoteAvailable);
        }
      }
    } catch {
      if (mounted.current && request === sequence.current) { statusError.current = true; setError(t("meeting.statusFailed")); }
    } finally {
      refreshing.current = false;
      if (mounted.current && request === sequence.current) setLoading(false);
    }
  }, [t]);

  useEffect(() => {
    mounted.current = true;
    void refresh(true);
    return () => { mounted.current = false; };
  }, [refresh]);

  useEffect(() => {
    const interval = status.phase === "idle" ? 5_000 : 1_000;
    const timer = window.setInterval(() => void refresh(status.phase !== "recording"), interval);
    return () => window.clearInterval(timer);
  }, [refresh, status.phase]);

  useEffect(() => () => {
    if (passageTimer.current !== null) window.clearTimeout(passageTimer.current);
  }, []);

  useEffect(() => {
    if (status.phase === "idle" && !loading) void refresh(true);
  // Only transition completion into a history refresh; including refresh would loop.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [status.phase]);

  const recording = status.phase === "recording";
  const finalizing = status.phase === "finalizing";
  const available = status.youAvailable || status.remoteAvailable;
  const selected = you || remote;
  const partial = you !== remote;

  async function start() {
    if (busy || !selected || recording || finalizing) return;
    setBusy(true); setError(null); statusError.current = false;
    try {
      const next = await api.startMeetingRecording({ you, remote });
      if (!mounted.current) return;
      setStatus(next); setError(next.error);
    } catch { if (mounted.current) { statusError.current = false; setError(t("meeting.startFailed")); } }
    finally { if (mounted.current) setBusy(false); }
  }

  async function stop() {
    if (busy || (!recording && !finalizing)) return;
    setBusy(true); setError(null); statusError.current = false;
    try {
      const next = await api.stopMeetingRecording();
      if (!mounted.current) return;
      setStatus(next); setError(next.error);
      void refresh(true);
    } catch { if (mounted.current) { statusError.current = false; setError(t("meeting.stopFailed")); } }
    finally { if (mounted.current) setBusy(false); }
  }

  async function play(item: MeetingRecordingSummary) {
    await playPassage(item);
  }

  async function playPassage(item: MeetingRecordingSummary, startMs = 0, endMs: number | null = null, segmentKey: string | null = null) {
    if (!existingRecordingIds.current.has(item.id) || deletingRecording.current === item.id) return;
    const request = ++playbackRequest.current;
    clearPassage();
    playbackSession.current = null;
    audio.current?.pause();
    setPlaying(null);
    setError(null);
    try {
      const source = await api.meetingPlaybackSource(item.id);
      if (!mounted.current || request !== playbackRequest.current || !existingRecordingIds.current.has(item.id) || deletingRecording.current === item.id) return;
      if (audio.current) {
        playbackSession.current = { request, id: item.id, startMs, endMs, key: segmentKey, awaitingSeek: true, seekReadyAt: null };
        audio.current.src = source.kind === "file" ? convertFileSrc(source.path) : source.url;
        audio.current.load();
        setPlayerMeeting(item.id);
        setPlaying(item.id);
        setActiveSegment(segmentKey);
      }
    } catch { if (mounted.current && request === playbackRequest.current) { clearPassage(); setPlaying(null); setError(t("meeting.playbackFailed")); } }
  }

  async function remove(item: MeetingRecordingSummary) {
    if (busy || !items.some(({ id }) => id === item.id)) return;
    deletingRecording.current = item.id;
    setBusy(true); setError(null);
    try {
      transcriptRequest.current[item.id] = (transcriptRequest.current[item.id] ?? 0) + 1;
      delete transcriptLoads.current[item.id];
      notesRequest.current[item.id] = (notesRequest.current[item.id] ?? 0) + 1;
      if (expandedAsk === item.id) { ++askRequest.current; setExpandedAsk(null); setAskQuestion(""); setAskResult(null); setAskError(null); setAsking(false); }
      if (playerMeeting === item.id && audio.current) { ++playbackRequest.current; playbackSession.current = null; clearPassage(); audio.current.pause(); audio.current.removeAttribute("src"); audio.current.load(); setPlaying(null); setPlayerMeeting(null); }
      await api.deleteMeetingRecording(item.id);
      existingRecordingIds.current.delete(item.id);
      if (mounted.current) { setItems((current) => current.filter(({ id }) => id !== item.id)); setTranscripts((current) => { const next = { ...current }; delete next[item.id]; return next; }); setNotes((current) => { const next = { ...current }; delete next[item.id]; return next; }); if (expandedNotes === item.id) setExpandedNotes(null); if (expandedInsights === item.id) setExpandedInsights(null); setConfirming(null); }
    } catch { if (mounted.current) setError(t("meeting.deleteFailed")); }
    finally { if (deletingRecording.current === item.id) deletingRecording.current = null; if (mounted.current) setBusy(false); }
  }

  async function loadTranscript(item: MeetingRecordingSummary) {
    const pending = transcriptLoads.current[item.id];
    if (pending) { await pending; return; }
    const request = (transcriptRequest.current[item.id] ?? 0) + 1;
    transcriptRequest.current[item.id] = request;
    const task = (async () => {
      try {
        const transcript = await api.getMeetingTranscript(item.id);
        if (mounted.current && transcriptRequest.current[item.id] === request && existingRecordingIds.current.has(item.id)) setTranscripts((current) => ({ ...current, [item.id]: transcript }));
      } catch { if (mounted.current && transcriptRequest.current[item.id] === request && existingRecordingIds.current.has(item.id)) setTranscripts((current) => ({ ...current, [item.id]: { state: "failed", segments: [], error: "processingFailed" } })); }
    })();
    transcriptLoads.current[item.id] = task;
    try { await task; }
    finally { if (transcriptLoads.current[item.id] === task) delete transcriptLoads.current[item.id]; }
  }

  async function revealTranscript(item: MeetingRecordingSummary) {
    if (expandedTranscript === item.id) { setExpandedTranscript(null); return; }
    setExpandedTranscript(item.id);
    if (transcriptFor(item).state !== "processing" && transcripts[item.id]) return;
    await loadTranscript(item);
  }

  async function openTranscript(item: MeetingRecordingSummary) {
    if (expandedTranscript !== item.id) setExpandedTranscript(item.id);
    if (!transcripts[item.id]) await loadTranscript(item);
  }

  async function createTranscript(item: MeetingRecordingSummary) {
    if (busy || !existingRecordingIds.current.has(item.id)) return;
    const request = (transcriptRequest.current[item.id] ?? 0) + 1;
    transcriptRequest.current[item.id] = request;
    delete transcriptLoads.current[item.id];
    setBusy(true); setError(null);
    try {
      const transcript = await api.startMeetingTranscription(item.id);
      if (mounted.current && transcriptRequest.current[item.id] === request && existingRecordingIds.current.has(item.id)) setTranscripts((current) => ({ ...current, [item.id]: transcript }));
    } catch (reason) { if (mounted.current && transcriptRequest.current[item.id] === request && existingRecordingIds.current.has(item.id)) {
      const code = typeof reason === "object" && reason && "code" in reason ? (reason as { code?: string }).code : undefined;
      const transcript: MeetingTranscript = code === "transcriptionBusy"
        ? { state: "notStarted", segments: [], error: "transcriptionBusy" }
        : { state: "failed", segments: [], error: "processingFailed" };
      setTranscripts((current) => ({ ...current, [item.id]: transcript }));
    } }
    finally { if (mounted.current) setBusy(false); }
  }

  async function loadNotes(item: MeetingRecordingSummary) {
    const request = (notesRequest.current[item.id] ?? 0) + 1;
    notesRequest.current[item.id] = request;
    try {
      const nextNotes = await api.getMeetingNotes(item.id);
      if (mounted.current && notesRequest.current[item.id] === request && items.some(({ id }) => id === item.id)) setNotes((current) => ({ ...current, [item.id]: nextNotes }));
    } catch {
      if (mounted.current && notesRequest.current[item.id] === request && items.some(({ id }) => id === item.id)) setNotes((current) => ({ ...current, [item.id]: { state: "failed", summary: [], decisions: [], actionItems: [], error: "processingFailed" } }));
    }
  }

  async function revealNotes(item: MeetingRecordingSummary) {
    if (expandedNotes === item.id) { setTranscriptConsent(null); setExpandedNotes(null); return; }
    setTranscriptConsent(null);
    setExpandedNotes(item.id);
    void loadInferenceStatus();
    if (notes[item.id]) return;
    await loadNotes(item);
  }

  async function createNotes(item: MeetingRecordingSummary) {
    if (busy) return;
    const selection = inferenceSelection({ action: "notes", id: item.id });
    if (!selection) return;
    const request = (notesRequest.current[item.id] ?? 0) + 1;
    notesRequest.current[item.id] = request;
    setBusy(true); setError(null);
    try {
      const nextNotes = await api.startMeetingNotes({ id: item.id, selection });
      if (mounted.current && notesRequest.current[item.id] === request && items.some(({ id }) => id === item.id)) setNotes((current) => ({ ...current, [item.id]: nextNotes }));
    } catch (reason) {
      if (mounted.current && notesRequest.current[item.id] === request && items.some(({ id }) => id === item.id)) {
        const code = typeof reason === "object" && reason && "code" in reason ? (reason as { code?: string }).code : undefined;
        setNotes((current) => ({ ...current, [item.id]: { state: "failed", summary: [], decisions: [], actionItems: [], error: code && code in notesErrorKey ? code as MeetingNotesError : "processingFailed" } }));
      }
    } finally { if (mounted.current) setBusy(false); }
  }

  function resetAsk() {
    ++askRequest.current;
    setAskResult(null);
    setAskError(null);
    setAsking(false);
  }

  async function revealAsk(item: MeetingRecordingSummary) {
    if (expandedAsk === item.id) {
      resetAsk();
      setExpandedAsk(null);
      setAskQuestion("");
      setTranscriptConsent(null);
      return;
    }
    resetAsk();
    setTranscriptConsent(null);
    setExpandedAsk(item.id);
    setAskQuestion("");
    void loadInferenceStatus();
    if (!transcripts[item.id]) await loadTranscript(item);
  }

  async function revealInsights(item: MeetingRecordingSummary) {
    if (expandedInsights === item.id) { setExpandedInsights(null); return; }
    setExpandedInsights(item.id);
    if (!transcripts[item.id]) await loadTranscript(item);
  }

  async function ask(item: MeetingRecordingSummary) {
    const question = askQuestion.trim();
    if (asking || !question || Array.from(question).length > 2000) return;
    const selection = inferenceSelection({ action: "ask", id: item.id, question });
    if (!selection) return;
    const request = ++askRequest.current;
    setAsking(true); setAskError(null); setAskResult(null);
    try {
      const result = await api.askMeeting({ id: item.id, question, selection });
      if (mounted.current && askRequest.current === request && expandedAsk === item.id && items.some(({ id }) => id === item.id)) setAskResult(result);
    } catch (reason) {
      const code = typeof reason === "object" && reason && "code" in reason ? (reason as { code?: string }).code : undefined;
      if (mounted.current && askRequest.current === request && expandedAsk === item.id && items.some(({ id }) => id === item.id)) setAskError(code && code in askErrorKey ? code as MeetingAskError : "processingFailed");
    } finally {
      if (mounted.current && askRequest.current === request) setAsking(false);
    }
  }

  async function loadInferenceStatus() {
    if (inferenceLoading) return;
    setInferenceLoading(true); setProviderError(null);
    try {
      const next = await api.getMeetingInferenceStatus();
      if (!mounted.current) return;
      setInferenceStatus(next);
      setProvider(next.openAiAvailable ? "openAi" : "ollama");
    } catch {
      if (mounted.current) setProviderError("openAiUnavailable");
    } finally { if (mounted.current) setInferenceLoading(false); }
  }

  function inferenceSelection(target: { action: "notes" | "ask"; id: string; question?: string }): MeetingInferenceSelection | null {
    if (provider === "ollama") return { provider: "ollama" };
    if (!inferenceStatus?.openAiAvailable) { setProviderError("openAiUnavailable"); return null; }
    if (!inferenceStatus.openAiKeyConfigured) { setProviderError("openAiKeyRequired"); return null; }
    if (transcriptConsent?.action !== target.action || transcriptConsent.id !== target.id || transcriptConsent.question !== target.question) { setProviderError("openAiConsentRequired"); return null; }
    setTranscriptConsent(null);
    return { provider: "openAi", transcriptConsent: true };
  }

  const previousSettingsVersion = useRef(inferenceSettingsVersion);
  useEffect(() => {
    if (previousSettingsVersion.current === inferenceSettingsVersion) return;
    previousSettingsVersion.current = inferenceSettingsVersion;
    void loadInferenceStatus();
  }, [inferenceSettingsVersion]);

  const transcriptFor = (item: MeetingRecordingSummary) => transcripts[item.id] ?? { state: item.transcriptState ?? "notStarted", segments: [], error: null } as MeetingTranscript;

  const beginPlayback = useCallback(() => {
    const session = playbackSession.current;
    if (!session || !session.awaitingSeek || session.request !== playbackRequest.current || !audio.current) return;
    session.awaitingSeek = false;
    session.seekReadyAt = Date.now();
    void Promise.resolve(audio.current.play()).then(schedulePassageEnd).catch(() => {
      if (mounted.current && session.request === playbackRequest.current) { clearPassage(); setPlaying(null); setError(t("meeting.playbackFailed")); }
    });
  }, [clearPassage, schedulePassageEnd, t]);

  useEffect(() => {
    const expanded = [...new Set([expandedTranscript, expandedInsights].filter((id): id is string => Boolean(id)))];
    const processing = expanded.map((id) => items.find((item) => item.id === id)).filter((item): item is MeetingRecordingSummary => Boolean(item) && transcriptFor(item!).state === "processing");
    if (processing.length === 0) return;
    const timer = window.setInterval(() => processing.forEach((item) => void loadTranscript(item)), 1_000);
    return () => window.clearInterval(timer);
  }, [expandedTranscript, expandedInsights, items, transcripts]);

  useEffect(() => {
    const item = expandedNotes ? items.find(({ id }) => id === expandedNotes) : undefined;
    if (!item || notes[item.id]?.state !== "processing") return;
    const timer = window.setInterval(() => void loadNotes(item), 1_000);
    return () => window.clearInterval(timer);
  }, [expandedNotes, items, notes]);

  useEffect(() => {
    const item = expandedNotes ? items.find(({ id }) => id === expandedNotes) : undefined;
    if (!item || notes[item.id]?.error !== "transcriptUnavailable" || transcripts[item.id]?.state !== "ready") return;
    void loadNotes(item);
  }, [expandedNotes, items, notes, transcripts]);

  const statusText = loading ? t("meeting.loading") : recording ? t("meeting.recording", { elapsed: duration(status.elapsedMs) })
    : finalizing ? t("meeting.saving") : status.phase === "error" || error ? t("meeting.attention") : t("meeting.ready");

  return <section className={`meeting-recording ${helpOpen ? "meeting-recording-help" : ""} ${recording || finalizing ? "is-active" : ""}`} aria-labelledby="meeting-title" hidden={helpOpen && !recording && !finalizing}>
    <div className="meeting-headline">
      <div><h2 id="meeting-title">{t("meeting.title")}</h2><p>{t("meeting.closeSaves")}</p></div>
      <span className={`status ${recording ? "on" : ""}`} role="status"><span className={finalizing ? "status-spinner" : "status-dot"} aria-hidden="true" />{statusText}</span>
      {(recording || finalizing) ? <span className="meeting-active-sources">{sourceLabel(status, t)}{status.gapCount > 0 ? ` · ${t("meeting.gaps", { count: status.gapCount })}` : null}{(status.you && !status.youAvailable) || (status.remote && !status.remoteAvailable) ? ` · ${t("meeting.sourceLost")}` : null}</span> : null}
      {(recording || finalizing) ? <button className="secondary meeting-stop" disabled={busy} onClick={() => void stop()}>{finalizing ? t("meeting.saving") : t("meeting.stop")}</button> : null}
    </div>
    {!helpOpen ? <div className="meeting-full">
      <fieldset disabled={recording || finalizing || busy || !available} className="meeting-sources">
        <legend>{t("meeting.capture")}</legend>
        <label><input type="checkbox" checked={you} disabled={!status.youAvailable} onChange={(event) => setYou(event.target.checked)} />{t("meeting.sourceYou")} <span>{status.youAvailable ? t("meeting.readySource") : t("meeting.unavailableSource")}</span></label>
        <label><input type="checkbox" checked={remote} disabled={!status.remoteAvailable} onChange={(event) => setRemote(event.target.checked)} />{t("meeting.sourceRemote")} <span>{status.remoteAvailable ? t("meeting.readySource") : t("meeting.unavailableSource")}</span></label>
      </fieldset>
      {!available && !loading ? <p className="meeting-hint">{t("meeting.noneReady")}</p> : null}
      {partial && selected ? <p className="meeting-hint">{t("meeting.partial")}</p> : null}
      {recording && status.gapCount > 0 ? <p className="meeting-hint" role="status">{t("meeting.gaps", { count: status.gapCount })}</p> : null}
      {error ? <p className="meeting-error" role="alert">{error} <button className="text-button" onClick={() => void refresh(true)}>{t("meeting.retry")}</button></p> : null}
      {!recording && !finalizing ? <button className="primary meeting-start" disabled={busy || !available || !selected} onClick={() => void start()}>{t("meeting.record")}</button> : null}
      <div className="meeting-history" aria-live="polite"><h3>{t("meeting.history")}</h3>
        {loading ? <p>{t("meeting.loading")}</p> : items.length === 0 ? <p>{t("meeting.empty")}</p> : <ul>{items.map((item) => <MeetingHistoryItem
          key={item.id}
          item={item}
          language={language}
          transcript={transcriptFor(item)}
          insightsLoading={expandedInsights === item.id && !transcripts[item.id]}
          transcriptExpanded={expandedTranscript === item.id}
          notes={notes[item.id]}
          notesExpanded={expandedNotes === item.id}
          askExpanded={expandedAsk === item.id}
          insightsExpanded={expandedInsights === item.id}
          askQuestion={expandedAsk === item.id ? askQuestion : ""}
          askResult={expandedAsk === item.id ? askResult : null}
          askError={expandedAsk === item.id ? askError : null}
          asking={expandedAsk === item.id && asking}
          inferenceStatus={inferenceStatus}
          inferenceLoading={inferenceLoading}
          provider={provider}
          notesTranscriptConsent={transcriptConsent?.action === "notes" && transcriptConsent.id === item.id}
          askTranscriptConsent={transcriptConsent?.action === "ask" && transcriptConsent.id === item.id && transcriptConsent.question === askQuestion.trim()}
          providerError={providerError}
          onOpenMeetingSettings={onOpenMeetingSettings}
          confirming={confirming === item.id}
          playing={playing === item.id}
          activeSegment={activeSegment}
          busy={busy}
          t={t}
          onPlay={() => void play(item)}
          onTranscript={() => void revealTranscript(item)}
          onOpenTranscript={() => void openTranscript(item)}
          onCreateTranscript={() => void createTranscript(item)}
          onPlayPassage={(startMs, endMs, key) => void playPassage(item, startMs, endMs, key)}
          onRefreshTranscript={() => void loadTranscript(item)}
          onNotes={() => void revealNotes(item)}
          onCreateNotes={() => void createNotes(item)}
          onRefreshNotes={() => void loadNotes(item)}
          onAsk={() => void revealAsk(item)}
          onInsights={() => void revealInsights(item)}
          onAskQuestionChange={(question) => { if (expandedAsk === item.id) { resetAsk(); setTranscriptConsent(null); setAskQuestion(question); } }}
          onSubmitAsk={() => void ask(item)}
          onProviderChange={(nextProvider) => { setProvider(nextProvider); setProviderError(null); setTranscriptConsent(null); }}
          onNotesTranscriptConsentChange={(consent) => { setTranscriptConsent(consent ? { action: "notes", id: item.id } : null); setProviderError(null); }}
          onAskTranscriptConsentChange={(consent) => { setTranscriptConsent(consent ? { action: "ask", id: item.id, question: askQuestion.trim() } : null); setProviderError(null); }}
          onConfirmDelete={() => setConfirming(item.id)}
          onCancelDelete={() => setConfirming(null)}
          onDelete={() => void remove(item)}
        />)}</ul>}
      </div>
      <audio
        ref={audio}
        controls
        hidden={!playerMeeting}
        onLoadedMetadata={() => {
          const session = playbackSession.current;
          if (!session || session.request !== playbackRequest.current || !audio.current) return;
          const target = Math.max(0, session.startMs / 1000);
          audio.current.currentTime = target;
          if (target === 0 && !audio.current.seeking) beginPlayback();
        }}
        onSeeked={() => {
          beginPlayback();
        }}
        onSeeking={() => {
          const session = playbackSession.current;
          const internalSeek = Boolean(session?.awaitingSeek) || Boolean(session && session.seekReadyAt !== null && Date.now() - session.seekReadyAt < 500);
          if (!internalSeek) clearPassage();
        }}
        onPlaying={schedulePassageEnd}
        onPause={() => {
          if (passageTimer.current !== null) window.clearTimeout(passageTimer.current);
          passageTimer.current = null;
        }}
        onRateChange={schedulePassageEnd}
        onTimeUpdate={() => {
          const session = playbackSession.current;
          if (session && session.endMs !== null && audio.current && audio.current.currentTime * 1000 >= session.endMs) stopAtPassageEnd();
        }}
        onError={() => { clearPassage(); setPlaying(null); setError(t("meeting.playbackFailed")); }}
        onEnded={() => { clearPassage(); setPlaying(null); playbackSession.current = null; }}
      />
    </div> : null}
  </section>;
}

type Translate = ReturnType<typeof useI18n>["t"];
type PlayPassage = (startMs: number, endMs: number, key: string) => void;

interface MeetingHistoryItemProps {
  item: MeetingRecordingSummary; language: string; transcript: MeetingTranscript; transcriptExpanded: boolean;
  insightsLoading: boolean;
  notes?: MeetingNotes; notesExpanded: boolean; confirming: boolean; playing: boolean; activeSegment: string | null;
  askExpanded: boolean; askQuestion: string; askResult: MeetingAskResult | null; askError: MeetingAskError | null; asking: boolean;
  inferenceStatus: MeetingInferenceStatus | null; inferenceLoading: boolean; provider: MeetingInferenceProvider; notesTranscriptConsent: boolean; askTranscriptConsent: boolean; providerError: MeetingAskError | null; onOpenMeetingSettings?: () => void;
  insightsExpanded: boolean;
  busy: boolean; t: Translate; onPlay: () => void; onTranscript: () => void; onCreateTranscript: () => void;
  onPlayPassage: PlayPassage; onRefreshTranscript: () => void; onOpenTranscript: () => void; onNotes: () => void; onCreateNotes: () => void;
  onRefreshNotes: () => void; onConfirmDelete: () => void; onCancelDelete: () => void; onDelete: () => void;
  onAsk: () => void; onInsights: () => void; onAskQuestionChange: (question: string) => void; onSubmitAsk: () => void;
  onProviderChange: (provider: MeetingInferenceProvider) => void; onNotesTranscriptConsentChange: (consent: boolean) => void; onAskTranscriptConsentChange: (consent: boolean) => void;
}

function MeetingHistoryItem({ item, language, transcript, transcriptExpanded, insightsLoading, notes, notesExpanded, askExpanded, insightsExpanded, askQuestion, askResult, askError, asking, inferenceStatus, inferenceLoading, provider, notesTranscriptConsent, askTranscriptConsent, providerError, onOpenMeetingSettings, confirming, playing, activeSegment, busy, t, onPlay, onTranscript, onCreateTranscript, onPlayPassage, onRefreshTranscript, onOpenTranscript, onNotes, onCreateNotes, onRefreshNotes, onAsk, onInsights, onAskQuestionChange, onSubmitAsk, onProviderChange, onNotesTranscriptConsentChange, onAskTranscriptConsentChange, onConfirmDelete, onCancelDelete, onDelete }: MeetingHistoryItemProps) {
  return <li className="meeting-item">
    <div className="meeting-item-details">
      <strong>{new Intl.DateTimeFormat(language, { dateStyle: "medium", timeStyle: "short" }).format(item.startedAtMs)}</strong>
      <span>{duration(item.durationMs)} · {sourceLabel(item, t)}</span>
      <span>{t("meeting.transcriptState", { state: t(transcriptStateKey[transcript.state]) })}</span>
      {item.incomplete ? <em>{t("meeting.interrupted")}</em> : null}
      {item.gapCount > 0 ? <em>{t("meeting.gaps", { count: item.gapCount })}</em> : null}
      {item.gaps.map((gap, index) => <em key={`${gap.source}-${gap.startMs}-${index}`}>{gap.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote")}: {duration(gap.startMs)}–{duration(gap.endMs)}</em>)}
    </div>
    <div className="meeting-item-actions">
      <button className="secondary" disabled={busy} onClick={onPlay}>{playing ? t("meeting.playing") : t("meeting.play")}</button>
      <button className="secondary" aria-expanded={transcriptExpanded} aria-controls={`transcript-${item.id}`} disabled={busy} onClick={onTranscript}>{t("meeting.transcript")}</button>
      <button className="secondary" aria-expanded={notesExpanded} aria-controls={`notes-${item.id}`} disabled={busy} onClick={onNotes}>{t("meeting.notes")}</button>
      <button className="secondary" aria-expanded={askExpanded} aria-controls={`ask-${item.id}`} disabled={busy} onClick={onAsk}>{t("meeting.ask")}</button>
      <button className="secondary" aria-expanded={insightsExpanded} aria-controls={`insights-${item.id}`} disabled={busy} onClick={onInsights}>{t("meeting.insights")}</button>
      {confirming ? <><span className="meeting-confirm">{t("meeting.deleteConfirm")}</span><button className="secondary" disabled={busy} onClick={onDelete}>{t("meeting.delete")}</button><button className="text-button" onClick={onCancelDelete}>{t("meeting.cancel")}</button></> : <button className="text-button" disabled={busy} onClick={onConfirmDelete}>{t("meeting.delete")}</button>}
    </div>
    {transcriptExpanded ? <Transcript item={item} transcript={transcript} activeSegment={activeSegment} busy={busy} t={t} onCreate={onCreateTranscript} onPlay={onPlayPassage} onRefresh={onRefreshTranscript} /> : null}
    {notesExpanded ? <Notes item={item} notes={notes} activeSegment={activeSegment} busy={busy} t={t} onCreate={onCreateNotes} onPlay={onPlayPassage} onRefresh={onRefreshNotes} inferenceStatus={inferenceStatus} inferenceLoading={inferenceLoading} provider={provider} transcriptConsent={notesTranscriptConsent} providerError={providerError} onOpenMeetingSettings={onOpenMeetingSettings} onProviderChange={onProviderChange} onTranscriptConsentChange={onNotesTranscriptConsentChange} /> : null}
    {askExpanded ? <Ask item={item} question={askQuestion} result={askResult} error={askError} asking={asking} transcript={transcript} busy={busy} activeSegment={activeSegment} t={t} onQuestionChange={onAskQuestionChange} onSubmit={onSubmitAsk} onCreateTranscript={onCreateTranscript} onRefreshTranscript={onRefreshTranscript} onOpenTranscript={onOpenTranscript} onPlay={onPlayPassage} inferenceStatus={inferenceStatus} inferenceLoading={inferenceLoading} provider={provider} transcriptConsent={askTranscriptConsent} providerError={providerError} onOpenMeetingSettings={onOpenMeetingSettings} onProviderChange={onProviderChange} onTranscriptConsentChange={onAskTranscriptConsentChange} /> : null}
    {insightsExpanded ? <Insights item={item} language={language} transcript={transcript} loading={insightsLoading} activeSegment={activeSegment} busy={busy} t={t} onCreateTranscript={onCreateTranscript} onRefreshTranscript={onRefreshTranscript} onPlay={onPlayPassage} /> : null}
  </li>;
}

interface TranscriptProps { item: MeetingRecordingSummary; transcript: MeetingTranscript; activeSegment: string | null; busy: boolean; t: Translate; onCreate: () => void; onPlay: PlayPassage; onRefresh: () => void; }

function Transcript({ item, transcript, activeSegment, busy, t, onCreate, onPlay, onRefresh }: TranscriptProps) {
  const error = transcript.error ? t(transcriptErrorKey[transcript.error]) : null;
  const failed = transcript.state === "failed" || transcript.error === "transcriptionBusy";
  return <section className="meeting-transcript" id={`transcript-${item.id}`} aria-label={t("meeting.transcript")}>
    {transcript.state === "notStarted" && !failed ? <><p>{t("meeting.transcriptReady")}</p><button className="secondary" disabled={busy} onClick={onCreate}>{t("meeting.createTranscript")}</button></> : null}
    {transcript.state === "processing" ? <p role="status">{t("meeting.transcriptWorking")}</p> : null}
    {failed ? <p className="meeting-error" role="alert">{error} {transcript.error === "cliMissing" || transcript.error === "modelMissing" ? <a href="https://github.com/NajiNasimi-AIYou/OpenKrisp/blob/main/docs/INSTALLATION.md#local-transcripts-optional" target="_blank" rel="noreferrer">{t("meeting.transcriptSetup")}</a> : null} <button className="text-button" disabled={busy} onClick={onCreate}>{t("meeting.retry")}</button></p> : null}
    {transcript.state === "ready" && transcript.segments.length === 0 ? <p>{t("meeting.transcriptEmpty")}</p> : null}
    {transcript.state === "ready" && transcript.segments.length > 0 ? <div className="meeting-transcript-segments">{transcript.segments.map((segment, index) => { const key = `${item.id}-${segment.startMs}-${index}`; return <button key={key} className={`meeting-transcript-segment ${activeSegment === key ? "is-active" : ""}`} aria-pressed={activeSegment === key} onClick={() => onPlay(segment.startMs, segment.endMs, key)}><span>{segment.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote")} · {duration(segment.startMs)}</span><span>{segment.text}</span></button>; })}</div> : null}
    {transcript.state === "processing" ? <button className="text-button meeting-transcript-refresh" onClick={onRefresh}>{t("meeting.refreshTranscript")}</button> : null}
  </section>;
}

interface InsightsProps {
  item: MeetingRecordingSummary; language: string; transcript: MeetingTranscript; loading: boolean; activeSegment: string | null; busy: boolean; t: Translate;
  onCreateTranscript: () => void; onRefreshTranscript: () => void; onPlay: PlayPassage;
}

function insightPercent(share: number, language: string) {
  return `${new Intl.NumberFormat(language, { maximumFractionDigits: 1 }).format(share)}%`;
}

function insightDuration(ms: number, language: string) {
  if (ms > 0 && ms < 1_000) return `${new Intl.NumberFormat(language, { maximumFractionDigits: 1 }).format(ms / 1_000)} s`;
  return duration(ms);
}

function insightTimestamp(ms: number, language: string) {
  if (ms > 0 && ms % 1_000 !== 0) return `${Math.floor(ms / 60_000)}:${new Intl.NumberFormat(language, { minimumIntegerDigits: 2, maximumFractionDigits: 3, useGrouping: false }).format((ms % 60_000) / 1_000)}`;
  return duration(ms);
}

function Insights({ item, language, transcript, loading, activeSegment, busy, t, onCreateTranscript, onRefreshTranscript, onPlay }: InsightsProps) {
  const error = transcript.error ? t(transcriptErrorKey[transcript.error]) : null;
  const failed = transcript.state === "failed" || transcript.error === "transcriptionBusy";
  if (loading) return <section className="meeting-insights" id={`insights-${item.id}`} aria-label={t("meeting.insights")}><p role="status">{t("meeting.insightsLoading")}</p></section>;
  if (transcript.state === "notStarted" && !failed) return <section className="meeting-insights" id={`insights-${item.id}`} aria-label={t("meeting.insights")}><p>{t("meeting.insightsNeedsTranscript")}</p><button className="secondary" disabled={busy} onClick={onCreateTranscript}>{t("meeting.createTranscript")}</button></section>;
  if (transcript.state === "processing") return <section className="meeting-insights" id={`insights-${item.id}`} aria-label={t("meeting.insights")}><p role="status">{t("meeting.insightsWorking")}</p><button className="text-button meeting-insights-refresh" onClick={onRefreshTranscript}>{t("meeting.refreshTranscript")}</button></section>;
  if (failed) return <section className="meeting-insights" id={`insights-${item.id}`} aria-label={t("meeting.insights")}><p className="meeting-error" role="alert">{error} <button className="text-button" disabled={busy} onClick={onCreateTranscript}>{t("meeting.retry")}</button></p></section>;

  const insights = deriveMeetingInsights(item, transcript.segments);
  const bothEmpty = insights.tracks.every(({ talkMs }) => talkMs === 0);
  const shareTracks = insights.tracks.filter((track) => track.share !== null);
  const displayedShares = new Map<"you" | "remote", number>();
  if (shareTracks.length === 2) {
    const first = Math.round(shareTracks[0]!.share! * 1_000) / 10;
    displayedShares.set(shareTracks[0]!.source, first);
    displayedShares.set(shareTracks[1]!.source, 100 - first);
  } else if (shareTracks.length === 1) displayedShares.set(shareTracks[0]!.source, 100);
  return <section className="meeting-insights" id={`insights-${item.id}`} aria-label={t("meeting.insights")}>
    {bothEmpty ? <p>{t("meeting.insightsNoSpeech")}</p> : <>
      <p className="meeting-insights-help">{t("meeting.insightsShareHelp")}</p>
      <section className="meeting-insight-summary" aria-label={t("meeting.insightsTalkTime")}><h4>{t("meeting.insightsTalkTime")}</h4><div className="meeting-insight-rows" role="list">
        {insights.tracks.map((track) => {
          const label = track.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote");
          const displayedShare = displayedShares.get(track.source);
          const detail = !track.captured ? t("meeting.insightsNotCaptured") : `${insightDuration(track.talkMs, language)} · ${displayedShare === undefined ? "" : insightPercent(displayedShare, language)}`;
          return <div className="meeting-insight-row" role="listitem" key={track.source}><span>{label}</span><span>{detail}</span></div>;
        })}
      </div></section>
      {insights.passages.length > 0 ? <section className="meeting-insight-passages" aria-label={t("meeting.insightsPassages")}><h4>{t("meeting.insightsPassages")}</h4><div>{insights.passages.map((segment, index) => {
        const source = segment.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote");
        const key = `${item.id}-insight-${segment.source}-${segment.startMs}-${segment.endMs}-${index}`;
        const range = `${insightTimestamp(segment.startMs, language)}–${insightTimestamp(segment.endMs, language)}`;
        const label = `${t("meeting.playPassage", { source, time: range })}`;
        return <button key={key} className={`meeting-insight-passage ${activeSegment === key ? "is-active" : ""}`} aria-label={label} aria-pressed={activeSegment === key} onClick={() => onPlay(segment.startMs, segment.endMs, key)}><span>{source} · {range}</span></button>;
      })}</div></section> : null}
    </>}
  </section>;
}

interface ProviderProps { inferenceStatus: MeetingInferenceStatus | null; inferenceLoading: boolean; provider: MeetingInferenceProvider; transcriptConsent: boolean; providerError: MeetingAskError | null; t: Translate; onProviderChange: (provider: MeetingInferenceProvider) => void; onTranscriptConsentChange: (consent: boolean) => void; onOpenMeetingSettings?: () => void; action: "notes" | "ask"; }
interface NotesProps extends Omit<ProviderProps, "action"> { item: MeetingRecordingSummary; notes?: MeetingNotes; activeSegment: string | null; busy: boolean; onCreate: () => void; onPlay: PlayPassage; onRefresh: () => void; }
const noteGroups = [
  ["summary", "meeting.notesSummary", "summary"],
  ["decisions", "meeting.notesDecisions", "decisions"],
  ["actionItems", "meeting.notesActionItems", "actionItems"],
] as const;

function Notes({ item, notes, activeSegment, busy, t, onCreate, onPlay, onRefresh, ...providerProps }: NotesProps) {
  if (!notes) return <section className="meeting-notes" id={`notes-${item.id}`} aria-label={t("meeting.notes")}><p role="status">{t("meeting.notesLoading")}</p></section>;
  const error = notes.error ? t(notesErrorKey[notes.error]) : null;
  const failed = notes.state === "failed" || Boolean(notes.error);
  const setupRequired = notes.error === "transcriptUnavailable" || notes.error === "serviceUnavailable" || notes.error === "modelMissing" || notes.error === "remoteModel";
  const groups = noteGroups.map(([category, heading, property]) => ({ category, heading, entries: notes[property] }));
  return <section className="meeting-notes" id={`notes-${item.id}`} aria-label={t("meeting.notes")}>
    {notes.state === "notStarted" && !notes.error ? <><p>{t("meeting.notesReady")}</p><ProviderControls {...providerProps} t={t} action="notes" /><button className="secondary" disabled={busy || providerProps.inferenceLoading} onClick={onCreate}>{t("meeting.generateNotes")}</button></> : null}
    {notes.state === "processing" ? <><p role="status">{t("meeting.notesWorking")}</p><button className="text-button meeting-notes-refresh" onClick={onRefresh}>{t("meeting.refreshNotes")}</button></> : null}
    {failed ? <><p className="meeting-error" role="alert">{error} {setupRequired ? <a href="https://github.com/NajiNasimi-AIYou/OpenKrisp/blob/main/docs/INSTALLATION.md#local-meeting-notes" target="_blank" rel="noreferrer">{t("meeting.notesSetup")}</a> : null}</p><ProviderControls {...providerProps} t={t} action="notes" /><button className="text-button" disabled={busy || providerProps.inferenceLoading} onClick={onCreate}>{t("meeting.retry")}</button></> : null}
    {notes.state === "ready" && groups.every(({ entries }) => entries.length === 0) ? <p>{t("meeting.notesEmpty")}</p> : null}
    {notes.state === "ready" ? <div className="meeting-notes-groups">{groups.map(({ category, heading, entries }) => entries.length > 0 ? <NoteGroup key={category} item={item} category={category} heading={heading} entries={entries} activeSegment={activeSegment} t={t} onPlay={onPlay} /> : null)}</div> : null}
  </section>;
}

interface AskProps extends Omit<ProviderProps, "action"> {
  item: MeetingRecordingSummary; question: string; result: MeetingAskResult | null; error: MeetingAskError | null;
  asking: boolean; transcript: MeetingTranscript; busy: boolean; activeSegment: string | null; t: Translate;
  onQuestionChange: (question: string) => void; onSubmit: () => void; onCreateTranscript: () => void;
  onRefreshTranscript: () => void; onOpenTranscript: () => void; onPlay: PlayPassage;
}

function Ask({ item, question, result, error, asking, transcript, busy, activeSegment, t, onQuestionChange, onSubmit, onCreateTranscript, onRefreshTranscript, onOpenTranscript, onPlay, ...providerProps }: AskProps) {
  const characterCount = Array.from(question).length;
  const questionInvalid = !question.trim() || characterCount > 2000;
  const recovery = error === "transcriptUnavailable";
  const tooLarge = error === "transcriptTooLarge";
  const transcriptReady = transcript.state === "ready";
  return <section className="meeting-ask" id={`ask-${item.id}`} aria-label={t("meeting.ask")}>
    <p>{t("meeting.askHelp")}</p>
    {!transcriptReady ? <div className="meeting-ask-recovery" role={transcript.state === "processing" ? "status" : undefined}>
      {transcript.state === "notStarted" ? <><p>{t("meeting.askTranscriptUnavailable")}</p><button className="secondary" disabled={busy} onClick={onCreateTranscript}>{t("meeting.createTranscript")}</button></> : null}
      {transcript.state === "processing" ? <><p>{t("meeting.transcriptWorking")}</p><button className="text-button" disabled={busy} onClick={onRefreshTranscript}>{t("meeting.refreshTranscript")}</button></> : null}
      {transcript.state === "failed" ? <><p>{t("meeting.askTranscriptUnavailable")}</p><button className="secondary" disabled={busy} onClick={onCreateTranscript}>{t("meeting.retry")}</button></> : null}
    </div> : <><ProviderControls {...providerProps} t={t} action="ask" /><form onSubmit={(event) => { event.preventDefault(); onSubmit(); }}>
      <label htmlFor={`ask-question-${item.id}`}>{t("meeting.askQuestion")}</label>
      <input id={`ask-question-${item.id}`} type="text" value={question} disabled={busy || asking} onChange={(event) => onQuestionChange(event.target.value)} />
      <div className="meeting-ask-actions"><span>{t("meeting.askLimit", { count: characterCount })}</span><button className="secondary" type="submit" disabled={busy || asking || questionInvalid}>{asking ? t("meeting.asking") : t("meeting.askSubmit")}</button></div>
    </form></>}
    {asking ? <p role="status">{t("meeting.asking")}</p> : null}
    {error ? <div className="meeting-error" role="alert"><p>{t(askErrorKey[error])}</p>{recovery ? <>
      {transcript.state === "notStarted" ? <button className="secondary" disabled={busy} onClick={onCreateTranscript}>{t("meeting.createTranscript")}</button> : null}
      {transcript.state === "processing" ? <button className="text-button" disabled={busy} onClick={onRefreshTranscript}>{t("meeting.refreshTranscript")}</button> : null}
      {transcript.state === "failed" ? <button className="secondary" disabled={busy} onClick={onCreateTranscript}>{t("meeting.retry")}</button> : null}
    </> : null}{tooLarge ? <button className="secondary" disabled={busy} onClick={onOpenTranscript}>{t("meeting.transcript")}</button> : null}{error === "modelMissing" || error === "remoteModel" ? <a href="https://github.com/NajiNasimi-AIYou/OpenKrisp/blob/main/docs/INSTALLATION.md#local-meeting-notes" target="_blank" rel="noreferrer">{t("meeting.askSetup")}</a> : null}{!tooLarge ? <button className="text-button" disabled={busy || asking || questionInvalid || !transcriptReady} onClick={onSubmit}>{t("meeting.retry")}</button> : null}</div> : null}
    {result?.status === "insufficient" ? <p className="meeting-ask-insufficient" role="status">{t("meeting.askInsufficient")}</p> : null}
    {result?.status === "answered" ? <div className="meeting-answer">{isExtractiveAnswer(result.answer, result.citations, t) ? <CitationList item={item} citations={result.citations} activeSegment={activeSegment} t={t} onPlay={onPlay} asAnswer /> : <><p>{result.answer}</p><CitationList item={item} citations={result.citations} activeSegment={activeSegment} t={t} onPlay={onPlay} /></>}</div> : null}
  </section>;
}

function ProviderControls({ inferenceStatus, inferenceLoading, provider, transcriptConsent, providerError, t, onProviderChange, onTranscriptConsentChange, onOpenMeetingSettings, action }: ProviderProps) {
  const isOpenAi = provider === "openAi";
  const openAiAvailable = inferenceStatus?.openAiAvailable ?? false;
  const configured = inferenceStatus?.openAiKeyConfigured ?? false;
  const disclosure = action === "notes" ? t("meeting.openAiNotesDisclosure") : t("meeting.openAiAskDisclosure");
  return <fieldset className="meeting-provider" disabled={inferenceLoading}>
    <legend>{t("meeting.provider")}</legend>
    {inferenceLoading ? <p role="status">{t("meeting.providerLoading")}</p> : <>
      {openAiAvailable ? <label><input type="radio" name={`meeting-provider-${action}`} checked={isOpenAi} onChange={() => onProviderChange("openAi")} />{t("meeting.providerOpenAi")}</label> : null}
      <label><input type="radio" name={`meeting-provider-${action}`} checked={provider === "ollama"} onChange={() => onProviderChange("ollama")} />{t("meeting.providerOllama")}</label>
      {isOpenAi ? <div className="meeting-openai">
        <p>{disclosure}</p>
        <div className="meeting-openai-key"><span>{configured ? t("meeting.openAiKeySaved") : t("meeting.openAiKeyRequired")}</span>{onOpenMeetingSettings ? <button className="text-button" type="button" onClick={onOpenMeetingSettings}>{t("meeting.openAiSettings")}</button> : null}</div>
        <label className="meeting-openai-consent"><input type="checkbox" checked={transcriptConsent} onChange={(event) => onTranscriptConsentChange(event.target.checked)} />{t("meeting.openAiConsent")}</label>
      </div> : <p>{t("meeting.ollamaLocal")}</p>}
      {providerError ? <p className="meeting-error" role="alert">{t(askErrorKey[providerError])}</p> : null}
    </>}
  </fieldset>;
}

function uniqueCitations(citations: Extract<MeetingAskResult, { status: "answered" }>["citations"]) {
  return citations.filter((citation, index) => citations.findIndex((candidate) => candidate.source === citation.source && candidate.startMs === citation.startMs && candidate.endMs === citation.endMs && candidate.text === citation.text) === index);
}

function normalizeAnswer(value: string) { return value.replace(/\s+/g, " ").trim(); }
function escapeRegExp(value: string) { return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"); }

function isExtractiveAnswer(answer: string, citations: Extract<MeetingAskResult, { status: "answered" }>["citations"], t: Translate) {
  const displayed = uniqueCitations(citations);
  if (displayed.length === 0) return false;
  const plain = normalizeAnswer(displayed.map(({ text }) => text).join(" "));
  const labelled = normalizeAnswer(displayed.map((citation) => `${citation.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote")} ${duration(citation.startMs)} ${citation.text}`).join(" "));
  const normalized = normalizeAnswer(answer);
  const withoutLabels = normalizeAnswer(displayed.reduce((value, citation) => {
    const source = citation.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote");
    const label = new RegExp(`${escapeRegExp(source)}\\s*(?:[·,:—-]\\s*)?(?:${escapeRegExp(duration(citation.startMs))}\\s*)?`, "g");
    return value.replace(label, "");
  }, answer));
  return normalized === plain || normalized === labelled || withoutLabels === plain;
}

function CitationList({ item, citations, activeSegment, t, onPlay, asAnswer = false }: { item: MeetingRecordingSummary; citations: Extract<MeetingAskResult, { status: "answered" }>["citations"]; activeSegment: string | null; t: Translate; onPlay: PlayPassage; asAnswer?: boolean }) {
  if (citations.length === 0) return null;
  const displayed = uniqueCitations(citations);
  return <section className="meeting-citations" aria-label={t(asAnswer ? "meeting.askAnswer" : "meeting.askCitations")}><h4>{t(asAnswer ? "meeting.askAnswer" : "meeting.askCitations")}</h4><ul>{displayed.map((citation, index) => {
    const source = citation.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote");
    const timestamp = duration(citation.startMs);
    const key = `${item.id}-ask-${citation.segmentIndex}-${citation.startMs}-${citation.endMs}-${index}`;
    const accessibleName = `${t("meeting.playPassage", { source, time: timestamp })}. ${citation.text}`;
    return <li key={key}><button className={`meeting-citation ${activeSegment === key ? "is-active" : ""}`} aria-label={accessibleName} aria-pressed={activeSegment === key} onClick={() => onPlay(citation.startMs, citation.endMs, key)}><span>{source} · {timestamp}</span><span>{citation.text}</span></button></li>;
  })}</ul></section>;
}

interface NoteGroupProps {
  item: MeetingRecordingSummary; category: string;
  heading: "meeting.notesSummary" | "meeting.notesDecisions" | "meeting.notesActionItems";
  entries: MeetingNotes["summary"]; activeSegment: string | null; t: Translate; onPlay: PlayPassage;
}

function NoteGroup({ item, category, heading, entries, activeSegment, t, onPlay }: NoteGroupProps) {
  return <section className="meeting-notes-group" aria-labelledby={`notes-${item.id}-${category}`}>
    <h4 id={`notes-${item.id}-${category}`}>{t(heading)}</h4>
    <ul>{entries.map((entry, index) => <NoteItem key={`${item.id}-note-${category}-${entry.startMs}-${entry.endMs}-${index}`} item={item} category={category} entry={entry} index={index} activeSegment={activeSegment} t={t} onPlay={onPlay} />)}</ul>
  </section>;
}

interface NoteItemProps { item: MeetingRecordingSummary; category: string; entry: MeetingNotes["summary"][number]; index: number; activeSegment: string | null; t: Translate; onPlay: PlayPassage; }

function NoteItem({ item, category, entry, index, activeSegment, t, onPlay }: NoteItemProps) {
  const key = `${item.id}-note-${category}-${entry.startMs}-${entry.endMs}-${index}`;
  const source = entry.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote");
  const timestamp = duration(entry.startMs);
  const metadata = [source, timestamp, entry.owner ? t("meeting.noteOwner", { owner: entry.owner }) : null, entry.dueDate ? t("meeting.noteDue", { due: entry.dueDate }) : null].filter(Boolean).join(" · ");
  const accessibleName = [entry.text, t("meeting.playPassage", { source, time: timestamp }), entry.owner ? t("meeting.noteOwner", { owner: entry.owner }) : null, entry.dueDate ? t("meeting.noteDue", { due: entry.dueDate }) : null].filter(Boolean).join(". ");
  return <li><button className={`meeting-note-item ${activeSegment === key ? "is-active" : ""}`} aria-label={accessibleName} aria-pressed={activeSegment === key} onClick={() => onPlay(entry.startMs, entry.endMs, key)}>
    <span>{entry.text}</span><small>{metadata}</small>
  </button></li>;
}
