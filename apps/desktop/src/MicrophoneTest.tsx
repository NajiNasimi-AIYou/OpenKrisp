import { useEffect, useRef, useState } from "react";
import { api, type DenoiseSettings, type MicTestStatus } from "./api";
import { useI18n } from "./i18n";

const activePhases = new Set<MicTestStatus["phase"]>(["preparing", "recording", "processing", "playing"]);

function formatDuration(milliseconds: number) {
  const seconds = Math.max(0, Math.ceil(milliseconds / 1000));
  return `0:${String(seconds).padStart(2, "0")}`;
}

function errorMessage(error: unknown, fallback: string) {
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") return error.message;
  return error instanceof Error && error.message ? error.message : fallback;
}

/** A deliberately opt-in, short lived microphone comparison. It never starts a capture while merely rendering. */
export function MicrophoneTest({ inputId, outputId, denoise, available, visible }: {
  inputId: string; outputId: string; denoise: DenoiseSettings; available: boolean; visible: boolean;
}) {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const [status, setStatus] = useState<MicTestStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [pollWake, setPollWake] = useState(0);
  const mounted = useRef(true);
  const requestVersion = useRef(0);
  const previousDevices = useRef(`${inputId}\u0000${outputId}`);
  const previousAvailable = useRef(available);
  const pollInFlight = useRef(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const record = useRef<HTMLButtonElement>(null);
  const stop = useRef<HTMLButtonElement>(null);
  const play = useRef<HTMLButtonElement>(null);
  const restoreFocus = useRef(false);

  const discard = () => Promise.resolve().then(() => api.controlMicTest("discard")).catch(() => undefined);
  const reset = (shouldDiscard: boolean, returnFocus = false) => {
    requestVersion.current += 1;
    setBusy(false);
    setStatus(null);
    setOpen(false);
    restoreFocus.current = returnFocus;
    if (shouldDiscard) void discard();
  };

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      requestVersion.current += 1;
      void discard();
    };
  }, []);

  useEffect(() => {
    const devices = `${inputId}\u0000${outputId}`;
    if (previousDevices.current !== devices) {
      previousDevices.current = devices;
      if (open || status) reset(true);
    }
  }, [inputId, outputId, open, status]);

  useEffect(() => {
    if (previousAvailable.current && !available && (open || status)) reset(true);
    previousAvailable.current = available;
  }, [available, open, status]);

  useEffect(() => {
    if (!visible && (open || status)) reset(true);
  }, [visible, open, status]);

  useEffect(() => {
    const onVisibilityChange = () => {
      if (document.visibilityState === "hidden" && (open || status)) reset(true);
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => document.removeEventListener("visibilitychange", onVisibilityChange);
  }, [open, status]);

  useEffect(() => {
    if (!status || !activePhases.has(status.phase) || busy || pollInFlight.current) return;
    const timeout = window.setTimeout(() => {
      if (pollInFlight.current || busy) return;
      const current = requestVersion.current;
      pollInFlight.current = true;
      void api.getMicTestStatus().then((next) => {
        if (mounted.current && current === requestVersion.current) {
          setStatus(next.phase === "idle" ? { ...next, phase: "error", error: t("microphone.testFailed") } : next);
        }
      }).catch((error: unknown) => {
        if (mounted.current && current === requestVersion.current) {
          setStatus((last) => last ? { ...last, phase: "error", error: errorMessage(error, t("microphone.testFailed")) } : last);
        }
      }).finally(() => {
        pollInFlight.current = false;
        if (mounted.current && current === requestVersion.current) setPollWake((wake) => wake + 1);
      });
    }, 250);
    return () => window.clearTimeout(timeout);
  }, [status?.phase, busy, pollWake, t]);

  useEffect(() => {
    if (!open) {
      if (restoreFocus.current) {
        restoreFocus.current = false;
        trigger.current?.focus();
      }
      return;
    }
    if (!status) record.current?.focus();
    else if (status.phase === "recording") stop.current?.focus();
    else if (status.phase === "ready" || status.phase === "playing") play.current?.focus();
  }, [open, status?.phase]);

  async function start() {
    if (busy || !available) return;
    const current = ++requestVersion.current;
    setBusy(true); setOpen(true); setStatus(null);
    try {
      const next = await api.startMicTest({ inputId, outputId, denoise: { ...denoise, enabled: true } });
      if (mounted.current && current === requestVersion.current) {
        setStatus(next.phase === "idle" ? { ...next, phase: "error", error: t("microphone.testFailed") } : next);
      }
    } catch (error) {
      if (mounted.current && current === requestVersion.current) {
        setStatus({ phase: "error", version: "cleaned", positionMs: 0, durationMs: 0, error: errorMessage(error, t("microphone.testFailed")) });
      }
    } finally {
      if (mounted.current && current === requestVersion.current) setBusy(false);
    }
  }

  async function control(action: "finish" | "play" | "pause" | "original" | "cleaned") {
    if (busy) return;
    const current = ++requestVersion.current;
    setBusy(true);
    try {
      const next = await api.controlMicTest(action);
      if (mounted.current && current === requestVersion.current) setStatus(next);
    } catch (error) {
      if (mounted.current && current === requestVersion.current) {
        setStatus((last) => ({ phase: "error", version: last?.version ?? "cleaned", positionMs: last?.positionMs ?? 0,
          durationMs: last?.durationMs ?? 0, error: errorMessage(error, t("microphone.testFailed")) }));
      }
    } finally {
      if (mounted.current && current === requestVersion.current) setBusy(false);
    }
  }

  if (!open) return <div className="microphone-test-entry"><button ref={trigger} className="secondary microphone-test-trigger" disabled={!available || busy} onClick={() => setOpen(true)}>{t("microphone.test")}</button>
    {!available ? <p className="device-hint">{t("microphone.testUnavailable")}</p> : null}</div>;

  const recording = status?.phase === "recording";
  const preparing = status?.phase === "preparing";
  const ready = status?.phase === "ready" || status?.phase === "playing";
  const playing = status?.phase === "playing";
  const remaining = Math.max(0, 8_000 - (status?.durationMs ?? status?.positionMs ?? 0));
  return <section className="microphone-test" aria-labelledby="microphone-test-title">
    <div className="microphone-test-heading"><h3 id="microphone-test-title">{t("microphone.testTitle")}</h3>
      <button className="quiet-button microphone-test-close" onClick={() => reset(true, true)} aria-label={t("microphone.testClose")}>{t("microphone.testClose")}</button></div>
    <p>{recording ? t("microphone.testRecording", { time: formatDuration(remaining) }) : preparing ? t("microphone.testPreparing") : status?.phase === "processing" ? t("microphone.testProcessing")
      : ready ? t("microphone.testPlayback", { position: formatDuration(status?.positionMs ?? 0), duration: formatDuration(status?.durationMs ?? 0) }) : t("microphone.testDescription")}</p>
    {status?.phase === "error" ? <div className="notice error" role="alert"><p>{status.error || t("microphone.testFailed")}</p><button className="text-button" disabled={busy} onClick={() => void start()}>{t("microphone.testRetry")}</button></div> : null}
    {!status ? <button ref={record} className="secondary microphone-test-action" disabled={busy || !available} onClick={() => void start()}>{t("microphone.testRecord")}</button> : null}
    {recording ? <button ref={stop} className="secondary microphone-test-action" disabled={busy} onClick={() => void control("finish")}>{t("microphone.testStop")}</button> : null}
    {ready ? <div className="microphone-test-review">
      <div className="microphone-test-versions" role="group" aria-label={t("microphone.testVersion")}>
        <button className={status?.version === "original" ? "is-selected" : ""} aria-pressed={status?.version === "original"} disabled={busy} onClick={() => void control("original")}>{t("microphone.testOriginal")}</button>
        <button className={status?.version === "cleaned" ? "is-selected" : ""} aria-pressed={status?.version === "cleaned"} disabled={busy} onClick={() => void control("cleaned")}>{t("microphone.testCleaned")}</button>
      </div>
      <button ref={play} className="secondary microphone-test-action" disabled={busy} onClick={() => void control(playing ? "pause" : "play")}>{playing ? t("microphone.testPause") : t("microphone.testPlay")}</button>
      <button className="text-button" disabled={busy} onClick={() => void start()}>{t("microphone.testAgain")}</button>
    </div> : null}
  </section>;
}
