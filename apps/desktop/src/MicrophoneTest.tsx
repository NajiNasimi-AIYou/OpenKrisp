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
  const [targetSpeakerIsolation, setTargetSpeakerIsolation] = useState(false);
  const [capturedIsolation, setCapturedIsolation] = useState<boolean | null>(null);
  const mounted = useRef(true);
  const requestVersion = useRef(0);
  const previousDevices = useRef(`${inputId}\u0000${outputId}`);
  const previousAvailable = useRef(available);
  const pollInFlight = useRef(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const record = useRef<HTMLButtonElement>(null);
  const stop = useRef<HTMLButtonElement>(null);
  const play = useRef<HTMLButtonElement>(null);
  const previewMode = useRef<HTMLSelectElement>(null);
  const restoreFocus = useRef(false);
  const discardInFlight = useRef<Promise<void> | null>(null);

  const discard = () => {
    if (discardInFlight.current) return discardInFlight.current;
    const pending = Promise.resolve().then(() => api.controlMicTest("discard")).then(() => undefined, () => undefined);
    discardInFlight.current = pending;
    void pending.finally(() => {
      if (discardInFlight.current === pending) discardInFlight.current = null;
    });
    return pending;
  };
  const localizedError = (next: MicTestStatus | null, fallback: string) => {
    switch (next?.errorCode) {
      case "voiceIsolationUnavailable": return t("microphone.testIsolationUnavailable");
      case "voiceIsolationFailed": return t("microphone.testIsolationFailed");
      case "insufficientVoiceAudio": return t("microphone.testInsufficientVoice");
      default: return next?.error || fallback;
    }
  };
  const failIsolation = (current: number) => {
    void discard();
    if (mounted.current && current === requestVersion.current) {
      setStatus({ phase: "error", version: "cleaned", positionMs: 0, durationMs: 0,
        error: t("microphone.testIsolationFailed"), errorCode: "voiceIsolationFailed" });
    }
  };
  const reset = (shouldDiscard: boolean, returnFocus = false) => {
    requestVersion.current += 1;
    setBusy(false);
    setStatus(null);
    setCapturedIsolation(null);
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
          if (capturedIsolation === true && next.targetSpeakerIsolation !== true) failIsolation(current);
          else setStatus(next.phase === "idle" ? { ...next, phase: "error", error: localizedError(next, t("microphone.testFailed")) } : { ...next, error: localizedError(next, t("microphone.testFailed")) });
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
  }, [status?.phase, busy, pollWake, t, capturedIsolation]);

  useEffect(() => {
    if (!open) {
      if (restoreFocus.current) {
        restoreFocus.current = false;
        trigger.current?.focus();
      }
      return;
    }
    if (!status) previewMode.current?.focus();
    else if (status.phase === "recording") stop.current?.focus();
    else if (status.phase === "ready" || status.phase === "playing") play.current?.focus();
  }, [open, status?.phase]);

  async function start() {
    if (busy || !available) return;
    const current = ++requestVersion.current;
    const isolationForCapture = targetSpeakerIsolation;
    setBusy(true); setOpen(true); setStatus(null); setCapturedIsolation(isolationForCapture);
    try {
      const pendingDiscard = discardInFlight.current;
      if (pendingDiscard) await pendingDiscard;
      if (!mounted.current || current !== requestVersion.current) return;
      const request = { inputId, outputId, denoise: { ...denoise, enabled: true },
        ...(isolationForCapture ? { targetSpeakerIsolation: true } : {}) };
      const next = await api.startMicTest(request);
      if (mounted.current && current === requestVersion.current) {
        if (isolationForCapture && next.targetSpeakerIsolation !== true) failIsolation(current);
        else setStatus(next.phase === "idle" ? { ...next, phase: "error", error: localizedError(next, t("microphone.testFailed")) } : { ...next, error: localizedError(next, t("microphone.testFailed")) });
      }
    } catch (error) {
      if (mounted.current && current === requestVersion.current) {
        setStatus({ phase: "error", version: "cleaned", positionMs: 0, durationMs: 0,
          error: isolationForCapture ? t("microphone.testIsolationFailed") : errorMessage(error, t("microphone.testFailed")) });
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
      if (mounted.current && current === requestVersion.current) {
        if (capturedIsolation === true && next.targetSpeakerIsolation !== true) failIsolation(current);
        else setStatus({ ...next, error: localizedError(next, t("microphone.testFailed")) });
      }
    } catch (error) {
      if (mounted.current && current === requestVersion.current) {
        setStatus((last) => ({ phase: "error", version: last?.version ?? "cleaned", positionMs: last?.positionMs ?? 0,
          durationMs: last?.durationMs ?? 0, error: capturedIsolation ? t("microphone.testIsolationFailed") : errorMessage(error, t("microphone.testFailed")) }));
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
  const capturedMode = capturedIsolation === true ? t("microphone.testVoiceIsolated") : t("microphone.testCleaned");
  const remaining = Math.max(0, 8_000 - (status?.durationMs ?? status?.positionMs ?? 0));
  return <section className="microphone-test" aria-labelledby="microphone-test-title">
    <div className="microphone-test-heading"><h3 id="microphone-test-title">{t("microphone.testTitle")}</h3>
      <button className="quiet-button microphone-test-close" onClick={() => reset(true, true)} aria-label={t("microphone.testClose")}>{t("microphone.testClose")}</button></div>
    <p>{recording ? t("microphone.testRecording", { time: formatDuration(remaining) }) : preparing ? t("microphone.testPreparing") : status?.phase === "processing" ? t("microphone.testProcessing")
      : ready ? t("microphone.testPlayback", { position: formatDuration(status?.positionMs ?? 0), duration: formatDuration(status?.durationMs ?? 0) }) : t("microphone.testDescription")}</p>
    <div className="microphone-test-mode">
      <label htmlFor="microphone-test-preview-mode">{t("microphone.testPreviewMode")}</label>
      <select ref={previewMode} id="microphone-test-preview-mode" value={targetSpeakerIsolation ? "isolate" : "denoise"} disabled={busy || recording || preparing || status?.phase === "processing"}
        onChange={(event) => setTargetSpeakerIsolation(event.target.value === "isolate")}>
        <option value="denoise">{t("microphone.testNoiseReduction")}</option>
        <option value="isolate">{t("microphone.voiceIsolation")}</option>
      </select>
      {targetSpeakerIsolation && !ready ? <p className="hint">{t("microphone.testIsolationHint")}</p> : null}
    </div>
    {status?.phase === "error" ? <div className="notice error" role="alert"><p>{status.error || t("microphone.testFailed")}</p><button className="text-button" disabled={busy} onClick={() => void start()}>{status.errorCode === "insufficientVoiceAudio" ? t("microphone.testRecordAgain") : t("microphone.testRetry")}</button></div> : null}
    {!status ? <button ref={record} className="secondary microphone-test-action" disabled={busy || !available} onClick={() => void start()}>{t("microphone.testRecord")}</button> : null}
    {recording ? <button ref={stop} className="secondary microphone-test-action" disabled={busy} onClick={() => void control("finish")}>{t("microphone.testStop")}</button> : null}
    {ready ? <div className="microphone-test-review">
      <div className="microphone-test-versions" role="group" aria-label={t("microphone.testVersion")}>
        <button className={status?.version === "original" ? "is-selected" : ""} aria-pressed={status?.version === "original"} disabled={busy} onClick={() => void control("original")}>{t("microphone.testOriginal")}</button>
        <button className={status?.version === "cleaned" ? "is-selected" : ""} aria-pressed={status?.version === "cleaned"} disabled={busy} onClick={() => void control("cleaned")}>{capturedMode}</button>
      </div>
      <button ref={play} className="secondary microphone-test-action" disabled={busy} onClick={() => void control(playing ? "pause" : "play")}>{playing ? t("microphone.testPause") : t("microphone.testPlay")}</button>
      <button className="text-button" disabled={busy} onClick={() => void start()}>{t("microphone.testAgain")}</button>
    </div> : null}
  </section>;
}
