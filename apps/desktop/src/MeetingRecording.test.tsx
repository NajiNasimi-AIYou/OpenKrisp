// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  getMeetingRecordingStatus: vi.fn(), startMeetingRecording: vi.fn(), stopMeetingRecording: vi.fn(),
  listMeetingRecordings: vi.fn(), deleteMeetingRecording: vi.fn(), meetingPlaybackSource: vi.fn(),
  getMeetingTranscript: vi.fn(), startMeetingTranscription: vi.fn(),
  getMeetingNotes: vi.fn(), startMeetingNotes: vi.fn(),
  askMeeting: vi.fn(),
  getMeetingInferenceStatus: vi.fn(), setMeetingOpenAiKey: vi.fn(), deleteMeetingOpenAiKey: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ convertFileSrc: (path: string) => `asset://${path}`, isTauri: () => false, invoke: vi.fn() }));
vi.mock("./api", () => ({ api: apiMocks }));

import { I18nProvider } from "./i18n";
import { MeetingRecording } from "./MeetingRecording";

let root: Root;
let host: HTMLDivElement;
const ready = { phase: "idle" as const, youAvailable: true, remoteAvailable: true, you: false, remote: false, elapsedMs: 0, gapCount: 0, error: null };
const recording = { ...ready, phase: "recording" as const, you: true, remote: true, elapsedMs: 65_000, gapCount: 2 };
const item = { id: "local-1", startedAtMs: Date.UTC(2026, 0, 2, 10), durationMs: 4_000, you: true, remote: false, incomplete: false, gaps: [], gapCount: 0 };

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.resetAllMocks();
  apiMocks.getMeetingRecordingStatus.mockResolvedValue(ready);
  apiMocks.listMeetingRecordings.mockResolvedValue([item]);
  apiMocks.startMeetingRecording.mockResolvedValue(recording);
  apiMocks.stopMeetingRecording.mockResolvedValue({ ...ready, phase: "finalizing" });
  apiMocks.meetingPlaybackSource.mockResolvedValue({ kind: "file", path: "/safe/meetings/local-1/playback.wav" });
  apiMocks.getMeetingTranscript.mockResolvedValue({ state: "notStarted", segments: [], error: null });
  apiMocks.getMeetingNotes.mockResolvedValue({ state: "notStarted", summary: [], decisions: [], actionItems: [], error: null });
  apiMocks.askMeeting.mockResolvedValue({ status: "insufficient", citations: [] });
  apiMocks.getMeetingInferenceStatus.mockResolvedValue({ openAiAvailable: false, openAiKeyConfigured: false });
  host = document.createElement("div"); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.restoreAllMocks(); });

function button(label: string) {
  const result = [...host.querySelectorAll("button")].find((node) => node.textContent === label);
  if (!result) throw new Error(`Missing button ${label}`);
  return result;
}
async function click(label: string) { await act(async () => { button(label).click(); }); }
async function render(helpOpen = false, onOpenMeetingSettings?: () => void) { await act(async () => root.render(<I18nProvider><MeetingRecording helpOpen={helpOpen} onOpenMeetingSettings={onOpenMeetingSettings} /></I18nProvider>)); }
function setInput(node: HTMLInputElement, value: string) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(node, value);
  node.dispatchEvent(new Event("input", { bubbles: true }));
}

describe("MeetingRecording", () => {
  it("starts only after an explicit action with the ready, selected sources and offers Stop", async () => {
    await render();
    expect(apiMocks.startMeetingRecording).not.toHaveBeenCalled();
    await click("Record meeting");
    expect(apiMocks.startMeetingRecording).toHaveBeenCalledWith({ you: true, remote: true });
    expect(host.textContent).toContain("Recording · 1:05");
    expect(button("Stop recording")).toBeTruthy();
    await click("Stop recording");
    expect(apiMocks.stopMeetingRecording).toHaveBeenCalledOnce();
  });

  it("keeps an active Stop control visible in Help", async () => {
    apiMocks.getMeetingRecordingStatus.mockResolvedValue(recording);
    await render(true);
    expect(host.textContent).toContain("Recording · 1:05");
    expect(button("Stop recording")).toBeTruthy();
  });

  it("retries a failed refresh without treating a stale request as a new recording", async () => {
    apiMocks.getMeetingRecordingStatus.mockRejectedValueOnce(new Error("offline")).mockResolvedValue(ready);
    await render();
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("Could not refresh");
    await click("Try again");
    expect(apiMocks.getMeetingRecordingStatus).toHaveBeenCalledTimes(2);
  });

  it("plays a validated local item and confirms inline before stopping playback and deleting it", async () => {
    await render();
    await click("Play");
    expect(apiMocks.meetingPlaybackSource).toHaveBeenCalledWith("local-1");
    expect(host.querySelector("audio")?.getAttribute("src")).toBe("asset:///safe/meetings/local-1/playback.wav");
    await click("Delete");
    expect(host.textContent).toContain("This cannot be undone.");
    await click("Delete");
    expect(apiMocks.deleteMeetingRecording).toHaveBeenCalledWith("local-1");
    expect(host.textContent).toContain("No local recordings yet.");
  });

  it("does not attach playback when its recording is pending deletion", async () => {
    let resolveSource!: (value: { kind: "file"; path: string }) => void;
    let resolveDelete!: () => void;
    apiMocks.meetingPlaybackSource.mockImplementationOnce(() => new Promise((resolve) => { resolveSource = resolve; }));
    apiMocks.deleteMeetingRecording.mockImplementationOnce(() => new Promise<void>((resolve) => { resolveDelete = resolve; }));
    await render(); await click("Play"); await click("Delete"); await click("Delete");
    await act(async () => { resolveSource({ kind: "file", path: "/safe/meetings/local-1/playback.wav" }); });
    expect(host.querySelector("audio")?.hidden).toBe(true);
    await act(async () => { resolveDelete(); });
    expect(host.textContent).toContain("No local recordings yet.");
  });

  it("uses the native loopback URL directly and keeps native audio seek controls", async () => {
    apiMocks.meetingPlaybackSource.mockResolvedValue({ kind: "loopback", url: "http://127.0.0.1:48152/recording.wav?token=validated" });
    await render(); await click("Play");
    const player = host.querySelector("audio")!;
    expect(player.getAttribute("src")).toBe("http://127.0.0.1:48152/recording.wav?token=validated");
    expect(player.controls).toBe(true);
    await act(async () => player.dispatchEvent(new Event("loadedmetadata")));
    expect(host.querySelector('[role="alert"]')).toBeNull();
  });

  it("surfaces a native playback error while keeping the selected meeting player available", async () => {
    await render(); await click("Play");
    const player = host.querySelector("audio")!;
    await act(async () => player.dispatchEvent(new Event("error")));
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("Could not play");
    expect(player.hidden).toBe(false);
  });

  it("does not delete when the inline confirmation is cancelled", async () => {
    await render(); await click("Delete"); await click("Cancel");
    expect(apiMocks.deleteMeetingRecording).not.toHaveBeenCalled();
  });

  it("creates a transcript on demand and plays a selected bounded passage after metadata", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", error: null, segments: [
      { source: "you", startMs: 1_250, endMs: 2_000, text: "Could you share the notes?" },
    ] });
    await render(); await click("Transcript");
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledWith("local-1");
    const segment = host.querySelector(".meeting-transcript-segment") as HTMLButtonElement;
    expect(segment.textContent).toContain("You · 0:01");
    await act(async () => segment.click());
    const player = host.querySelector("audio")!;
    expect(player.hidden).toBe(false);
    await act(async () => player.dispatchEvent(new Event("loadedmetadata")));
    await act(async () => player.dispatchEvent(new Event("seeked")));
    expect(player.currentTime).toBeCloseTo(1.25);
    await act(async () => { player.currentTime = 2; player.dispatchEvent(new Event("timeupdate")); });
    expect(host.textContent).toContain("Play");
    expect(segment.getAttribute("aria-pressed")).toBe("false");
  });

  it("retries an interrupted transcript with concrete local setup guidance", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "failed", segments: [], error: "modelMissing" });
    apiMocks.startMeetingTranscription.mockResolvedValue({ state: "processing", segments: [], error: null });
    await render(); await click("Transcript");
    expect(host.textContent).toContain("ggml-base.bin speech model is missing");
    expect(host.querySelector('a[href*="INSTALLATION.md#local-transcripts-optional"]')).toBeTruthy();
    await click("Try again");
    expect(apiMocks.startMeetingTranscription).toHaveBeenCalledWith("local-1");
    expect(host.textContent).toContain("Creating transcript");
  });

  it("starts ordinary playback at zero without waiting for a synthetic seeked event", async () => {
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
    await render(); await click("Play");
    const player = host.querySelector("audio")!;
    await act(async () => player.dispatchEvent(new Event("loadedmetadata")));
    expect(play).toHaveBeenCalledOnce();
  });

  it("keeps a busy transcription unstarted and offers a localized retry", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "notStarted", segments: [], error: null });
    apiMocks.startMeetingTranscription.mockResolvedValue({ state: "notStarted", segments: [], error: "transcriptionBusy" });
    await render(); await click("Transcript"); await click("Create transcript");
    expect(host.textContent).toContain("Another recording is being transcribed");
    expect(host.textContent).toContain("Transcript: not created");
    expect(button("Try again")).toBeTruthy();
  });

  it("polls only an expanded processing transcript and reconciles it when reopened", async () => {
    vi.useFakeTimers();
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "processing", segments: [], error: null });
    await render(); await click("Transcript");
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledTimes(1);
    await act(async () => { await vi.advanceTimersByTimeAsync(1_000); });
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledTimes(2);
    await click("Transcript");
    await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledTimes(2);
    await click("Transcript");
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledTimes(3);
    vi.useRealTimers();
  });

  it("loads persisted notes only on disclosure and generates them explicitly", async () => {
    apiMocks.startMeetingNotes.mockResolvedValue({ state: "processing", summary: [], decisions: [], actionItems: [], error: null });
    await render();
    expect(apiMocks.getMeetingNotes).not.toHaveBeenCalled();
    await click("Notes");
    expect(apiMocks.getMeetingNotes).toHaveBeenCalledWith("local-1");
    await click("Generate notes");
    expect(apiMocks.startMeetingNotes).toHaveBeenCalledWith({ id: "local-1", selection: { provider: "ollama" } });
  });

  it("plays every note category from its own source time", async () => {
    apiMocks.getMeetingNotes.mockResolvedValue({ state: "ready", error: null,
      summary: [{ text: "Shared timeline", segmentIndex: 0, source: "you", startMs: 1_250, endMs: 2_000, owner: null, dueDate: null }],
      decisions: [{ text: "Use local notes", segmentIndex: 1, source: "remote", startMs: 3_000, endMs: 4_000, owner: null, dueDate: null }],
      actionItems: [{ text: "Send draft", segmentIndex: 2, source: "you", startMs: 5_500, endMs: 7_000, owner: "Ana", dueDate: "2026-01-04" }],
    });
    await render(); await click("Notes");
    const entries = [...host.querySelectorAll<HTMLButtonElement>(".meeting-note-item")];
    expect(entries).toHaveLength(3);
    for (const [index, expectedStart] of [1.25, 3, 5.5].entries()) {
      await act(async () => entries[index]!.click());
      const player = host.querySelector("audio")!;
      await act(async () => { player.dispatchEvent(new Event("loadedmetadata")); player.dispatchEvent(new Event("seeked")); });
      expect(player.currentTime).toBeCloseTo(expectedStart);
    }
    expect(entries[2]!.getAttribute("aria-label")).toContain("Send draft");
    expect(entries[2]!.getAttribute("aria-label")).toContain("Play passage from You at 0:05");
    expect(host.textContent).toContain("Owner: Ana");
    expect(host.textContent).toContain("Due: 2026-01-04");
  });

  it("asks only on explicit submission and renders every answer citation as an audio passage control", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.askMeeting.mockResolvedValue({ status: "answered", answer: "The draft is due Friday.", citations: [
      { segmentIndex: 0, source: "you", startMs: 1_250, endMs: 2_000, text: "I will send the draft Friday." },
      { segmentIndex: 1, source: "remote", startMs: 3_000, endMs: 4_000, text: "Friday works for me." },
    ] });
    await render(); await click("Ask");
    const question = host.querySelector<HTMLInputElement>("input[type=text]")!;
    await act(async () => { setInput(question, "When is the draft due?"); });
    await click("Ask question");
    expect(apiMocks.askMeeting).toHaveBeenCalledWith({ id: "local-1", question: "When is the draft due?", selection: { provider: "ollama" } });
    expect(host.textContent).toContain("The draft is due Friday.");
    const citations = [...host.querySelectorAll<HTMLButtonElement>(".meeting-citation")];
    expect(citations).toHaveLength(2);
    expect(citations[1]!.getAttribute("aria-label")).toContain("Play passage from Remote at 0:03");
    await act(async () => citations[1]!.click());
    const player = host.querySelector("audio")!;
    await act(async () => { player.dispatchEvent(new Event("loadedmetadata")); player.dispatchEvent(new Event("seeked")); });
    expect(player.currentTime).toBeCloseTo(3);
    expect(citations[1]!.getAttribute("aria-pressed")).toBe("true");
  });

  it("defaults to OpenAI when available, hands missing keys to Settings, and requires per-action transcript consent", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.getMeetingInferenceStatus.mockResolvedValue({ openAiAvailable: true, openAiKeyConfigured: true });
    const openSettings = vi.fn();
    await render(false, openSettings); await click("Ask");
    const openAi = host.querySelector<HTMLInputElement>('input[type="radio"]')!;
    expect(openAi.checked).toBe(true);
    await click("OpenAI settings");
    expect(openSettings).toHaveBeenCalledOnce();
    const question = host.querySelector<HTMLInputElement>('input[type="text"]')!;
    await act(async () => { setInput(question, "What changed?"); });
    await click("Ask question");
    expect(apiMocks.askMeeting).not.toHaveBeenCalled();
    expect(host.textContent).toContain("Confirm transcript sharing");
    const consent = host.querySelector<HTMLInputElement>(".meeting-openai-consent input")!;
    await act(async () => consent.click());
    await act(async () => { setInput(question, "What changed next?"); });
    await click("Ask question");
    expect(apiMocks.askMeeting).not.toHaveBeenCalled();
    expect(host.textContent).toContain("Confirm transcript sharing");
    const renewedConsent = host.querySelector<HTMLInputElement>(".meeting-openai-consent input")!;
    expect(renewedConsent.checked).toBe(false);
    await act(async () => renewedConsent.click());
    await click("Ask question");
    expect(apiMocks.askMeeting).toHaveBeenLastCalledWith({ id: "local-1", question: "What changed next?", selection: { provider: "openAi", transcriptConsent: true } });
    expect(renewedConsent.checked).toBe(false);
  });

  it("allows an explicit Mac Ollama choice without cloud consent", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.getMeetingInferenceStatus.mockResolvedValue({ openAiAvailable: true, openAiKeyConfigured: true });
    await render(); await click("Ask");
    const ollama = [...host.querySelectorAll("label")].find((node) => node.textContent === "Ollama (local)")!;
    await act(async () => (ollama.querySelector("input") as HTMLInputElement).click());
    const question = host.querySelector<HTMLInputElement>('input[type="text"]')!;
    await act(async () => { setInput(question, "Keep this local"); });
    await click("Ask question");
    expect(apiMocks.askMeeting).toHaveBeenCalledWith({ id: "local-1", question: "Keep this local", selection: { provider: "ollama" } });
  });

  it("discards stale answers after an edit and permits a new question", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    let resolveFirst!: (value: { status: "answered"; answer: string; citations: [] }) => void;
    apiMocks.askMeeting.mockImplementationOnce(() => new Promise((resolve) => { resolveFirst = resolve; }));
    apiMocks.askMeeting.mockResolvedValueOnce({ status: "answered", answer: "Fresh answer", citations: [] });
    await render(); await click("Ask");
    const question = host.querySelector<HTMLInputElement>("input[type=text]")!;
    await act(async () => { setInput(question, "First question"); });
    await click("Ask question");
    await act(async () => { setInput(question, "Second question"); resolveFirst({ status: "answered", answer: "Stale answer", citations: [] }); });
    expect(host.textContent).not.toContain("Stale answer");
    await click("Ask question");
    expect(apiMocks.askMeeting).toHaveBeenLastCalledWith({ id: "local-1", question: "Second question", selection: { provider: "ollama" } });
    expect(host.textContent).toContain("Fresh answer");
  });

  it("shows transcript recovery for unavailable questions and retries actionable errors", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.askMeeting.mockRejectedValueOnce({ code: "transcriptUnavailable" }).mockRejectedValueOnce({ code: "serviceUnavailable" });
    apiMocks.startMeetingTranscription.mockResolvedValue({ state: "processing", segments: [], error: null });
    await render(); await click("Ask");
    const question = host.querySelector<HTMLInputElement>("input[type=text]")!;
    await act(async () => { setInput(question, "What did we decide?"); });
    await click("Ask question");
    expect(host.textContent).toContain("A saved transcript is required");
    await click("Try again");
    expect(host.textContent).toContain("local Ollama question service is unavailable");
    await click("Try again");
    expect(apiMocks.askMeeting).toHaveBeenCalledTimes(3);
  });

  it("does not retry a transcript that exceeds the local Ask limit and offers its transcript instead", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.askMeeting.mockRejectedValueOnce({ code: "transcriptTooLarge" });
    await render(); await click("Transcript"); await click("Ask");
    const question = host.querySelector<HTMLInputElement>("input[type=text]")!;
    await act(async () => { setInput(question, "What did we decide?"); });
    await click("Ask question");
    expect(host.textContent).toContain("This transcript is too long for local Ask");
    expect([...host.querySelectorAll("button")].some((node) => node.textContent === "Try again")).toBe(false);
    const openTranscript = host.querySelector<HTMLButtonElement>(".meeting-ask .meeting-error button")!;
    await act(async () => openTranscript.click());
    expect(host.textContent).toContain("No speech was found in this recording.");
  });

  it("renders an exact extractive answer once as its labelled, playable passage", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", segments: [], error: null });
    apiMocks.askMeeting.mockResolvedValue({ status: "answered", answer: "You · 0:01 Send the proposal on Friday.", citations: [
      { segmentIndex: 0, source: "you", startMs: 1_250, endMs: 2_000, text: "Send the proposal on Friday." },
    ] });
    await render(); await click("Ask");
    const question = host.querySelector<HTMLInputElement>("input[type=text]")!;
    await act(async () => { setInput(question, "When should we send the proposal?"); });
    await click("Ask question");
    expect(host.textContent!.match(/Send the proposal on Friday\./g)).toHaveLength(1);
    expect(host.querySelector(".meeting-citations")?.getAttribute("aria-label")).toBe("Answer");
    const passage = host.querySelector<HTMLButtonElement>(".meeting-citation")!;
    await act(async () => passage.click());
    const player = host.querySelector("audio")!;
    await act(async () => { player.dispatchEvent(new Event("loadedmetadata")); player.dispatchEvent(new Event("seeked")); });
    expect(player.currentTime).toBeCloseTo(1.25);
  });

  it("shows localized, complementary talk-time shares and bounded Insight passages", async () => {
    apiMocks.listMeetingRecordings.mockResolvedValue([{ ...item, remote: true }]);
    apiMocks.getMeetingTranscript.mockResolvedValue({ state: "ready", error: null, segments: [
      { source: "you", startMs: 250, endMs: 1_000, text: "Short local point" },
      { source: "remote", startMs: 1_000, endMs: 3_000, text: "Remote response" },
    ] });
    await render(); await click("Insights");
    expect(host.textContent).toContain("Estimated talk time");
    expect(host.textContent).toContain("0.8 s · 27.3%");
    expect(host.textContent).toContain("0:02 · 72.7%");
    const passage = host.querySelector<HTMLButtonElement>(".meeting-insight-passage")!;
    expect(passage.textContent).toContain("0:00.25–0:01");
    await act(async () => passage.click());
    const player = host.querySelector("audio")!;
    await act(async () => { player.dispatchEvent(new Event("loadedmetadata")); player.dispatchEvent(new Event("seeked")); });
    expect(player.currentTime).toBeCloseTo(0.25);
    expect(passage.getAttribute("aria-pressed")).toBe("true");
  });

  it("labels a missing track without giving it a playback passage", async () => {
    apiMocks.getMeetingTranscript.mockResolvedValueOnce({ state: "ready", error: null, segments: [
      { source: "you", startMs: 0, endMs: 1_000, text: "Only local speech" },
    ] });
    await render(); await click("Insights");
    expect(host.textContent).toContain("RemoteNot captured");
    expect(host.querySelectorAll(".meeting-insight-passage")).toHaveLength(1);
  });

  it("deduplicates slow Insights polling reads instead of starving a delayed transcript", async () => {
    vi.useFakeTimers();
    apiMocks.listMeetingRecordings.mockResolvedValue([{ ...item, transcriptState: "processing" }]);
    let resolveTranscript!: (value: { state: "ready"; error: null; segments: [] }) => void;
    apiMocks.getMeetingTranscript.mockImplementation(() => new Promise((resolve) => { resolveTranscript = resolve; }));
    await render(); await click("Insights");
    await act(async () => { await vi.advanceTimersByTimeAsync(3_000); });
    expect(apiMocks.getMeetingTranscript).toHaveBeenCalledOnce();
    await act(async () => { resolveTranscript({ state: "ready", error: null, segments: [] }); });
    expect(host.textContent).toContain("talk time and shares are unavailable");
    vi.useRealTimers();
  });
});
