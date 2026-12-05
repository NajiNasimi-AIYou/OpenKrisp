import { convertFileSrc } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type MeetingRecordingStatus, type MeetingRecordingSummary } from "./api";
import { useI18n } from "./i18n";

const idleStatus: MeetingRecordingStatus = {
  phase: "idle", youAvailable: false, remoteAvailable: false, you: false, remote: false,
  elapsedMs: 0, gapCount: 0, error: null,
};

function duration(ms: number) {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

function sourceLabel(summary: Pick<MeetingRecordingSummary, "you" | "remote">, t: ReturnType<typeof useI18n>["t"]) {
  if (summary.you && summary.remote) return t("meeting.sourcesBoth");
  return summary.you ? t("meeting.sourceYou") : t("meeting.sourceRemote");
}

export function MeetingRecording({ helpOpen }: { helpOpen: boolean }) {
  const { t, language } = useI18n();
  const [status, setStatus] = useState(idleStatus);
  const [you, setYou] = useState(false);
  const [remote, setRemote] = useState(false);
  const [items, setItems] = useState<MeetingRecordingSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [playing, setPlaying] = useState<string | null>(null);
  const [confirming, setConfirming] = useState<string | null>(null);
  const audio = useRef<HTMLAudioElement>(null);
  const sequence = useRef(0);
  const refreshing = useRef(false);
  const mounted = useRef(true);
  const initializedSources = useRef(false);
  const statusError = useRef(false);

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
      if (nextItems) setItems(nextItems);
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
    if (busy || !items.some(({ id }) => id === item.id)) return;
    setBusy(true); setError(null);
    try {
      const source = await api.meetingPlaybackSource(item.id);
      if (!mounted.current || !items.some(({ id }) => id === item.id)) return;
      if (audio.current) {
        audio.current.src = source.kind === "file" ? convertFileSrc(source.path) : source.url;
        await audio.current.play();
        setPlaying(item.id);
      }
    } catch { if (mounted.current) setError(t("meeting.playbackFailed")); }
    finally { if (mounted.current) setBusy(false); }
  }

  async function remove(item: MeetingRecordingSummary) {
    if (busy || !items.some(({ id }) => id === item.id)) return;
    setBusy(true); setError(null);
    try {
      if (playing === item.id && audio.current) { audio.current.pause(); audio.current.removeAttribute("src"); audio.current.load(); setPlaying(null); }
      await api.deleteMeetingRecording(item.id);
      if (mounted.current) { setItems((current) => current.filter(({ id }) => id !== item.id)); setConfirming(null); }
    } catch { if (mounted.current) setError(t("meeting.deleteFailed")); }
    finally { if (mounted.current) setBusy(false); }
  }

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
        {loading ? <p>{t("meeting.loading")}</p> : items.length === 0 ? <p>{t("meeting.empty")}</p> : <ul>{items.map((item) => <li key={item.id} className="meeting-item">
          <div><strong>{new Intl.DateTimeFormat(language, { dateStyle: "medium", timeStyle: "short" }).format(item.startedAtMs)}</strong><span>{duration(item.durationMs)} · {sourceLabel(item, t)}</span>{item.incomplete ? <em>{t("meeting.interrupted")}</em> : null}{item.gapCount > 0 ? <em>{t("meeting.gaps", { count: item.gapCount })}</em> : null}{item.gaps.map((gap, index) => <em key={`${gap.source}-${gap.startMs}-${index}`}>{gap.source === "you" ? t("meeting.sourceYou") : t("meeting.sourceRemote")}: {duration(gap.startMs)}–{duration(gap.endMs)}</em>)}</div>
          <div className="meeting-item-actions"><button className="secondary" disabled={busy} onClick={() => void play(item)}>{playing === item.id ? t("meeting.playing") : t("meeting.play")}</button>{confirming === item.id ? <><span className="meeting-confirm">{t("meeting.deleteConfirm")}</span><button className="secondary" disabled={busy} onClick={() => void remove(item)}>{t("meeting.delete")}</button><button className="text-button" onClick={() => setConfirming(null)}>{t("meeting.cancel")}</button></> : <button className="text-button" disabled={busy} onClick={() => setConfirming(item.id)}>{t("meeting.delete")}</button>}</div>
        </li>)}</ul>}
      </div>
      <audio ref={audio} controls onLoadedMetadata={() => setError(null)} onError={() => { setPlaying(null); setError(t("meeting.playbackFailed")); }} onEnded={() => setPlaying(null)} hidden={!playing} />
    </div> : null}
  </section>;
}
