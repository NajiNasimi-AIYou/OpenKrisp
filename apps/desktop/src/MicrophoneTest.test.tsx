// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const apiMocks = vi.hoisted(() => ({
  startMicTest: vi.fn(), getMicTestStatus: vi.fn(), controlMicTest: vi.fn(),
}));
vi.mock("./api", () => ({ api: apiMocks }));

import { I18nProvider } from "./i18n";
import { MicrophoneTest } from "./MicrophoneTest";

let root: Root;
let host: HTMLDivElement;
const denoise = { enabled: false, attenuationLimitDb: 18, postFilterEnabled: false };
const recording = { phase: "recording" as const, version: "cleaned" as const, positionMs: 500, durationMs: 500, error: null };
const ready = { phase: "ready" as const, version: "cleaned" as const, positionMs: 0, durationMs: 8000, error: null };

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.resetAllMocks();
  apiMocks.startMicTest.mockResolvedValue(recording);
  apiMocks.controlMicTest.mockResolvedValue(ready);
  host = document.createElement("div"); document.body.append(host); root = createRoot(host);
});
afterEach(async () => { await act(async () => root.unmount()); host.remove(); vi.useRealTimers(); });

function button(label: string) {
  const result = [...host.querySelectorAll("button")].find((item) => item.textContent === label || item.getAttribute("aria-label") === label);
  if (!result) throw new Error(`Missing button ${label}`);
  return result;
}
async function click(label: string) { await act(async () => button(label).click()); }
async function render(visible = true, available = true) {
  await act(async () => root.render(<I18nProvider><MicrophoneTest inputId="input-1" outputId="output-1" denoise={denoise} available={available} visible={visible} /></I18nProvider>));
}

describe("MicrophoneTest", () => {
  it("requires an explicit record action and sends the selected devices with noise reduction enabled", async () => {
    await render();
    expect(apiMocks.startMicTest).not.toHaveBeenCalled();
    await click("Test microphone");
    expect(host.textContent).toContain("Record up to 8 seconds");
    expect(document.activeElement).toBe(button("Record 8-second sample"));
    expect(apiMocks.startMicTest).not.toHaveBeenCalled();
    await click("Record 8-second sample");
    expect(apiMocks.startMicTest).toHaveBeenCalledWith({ inputId: "input-1", outputId: "output-1", denoise: { ...denoise, enabled: true } });
    expect(button("Stop recording")).toBeTruthy();
  });

  it("stops early, compares in place, and discards on close", async () => {
    await render();
    await click("Test microphone"); await click("Record 8-second sample");
    await click("Stop recording");
    expect(apiMocks.controlMicTest).toHaveBeenCalledWith("finish");
    await click("Original");
    expect(apiMocks.controlMicTest).toHaveBeenLastCalledWith("original");
    await click("Close");
    expect(document.activeElement).toBe(button("Test microphone"));
    await Promise.resolve();
    expect(apiMocks.controlMicTest).toHaveBeenLastCalledWith("discard");
  });

  it("discards an open sample when the app becomes hidden", async () => {
    await render(); await click("Test microphone"); await click("Record 8-second sample");
    Object.defineProperty(document, "visibilityState", { configurable: true, value: "hidden" });
    await act(async () => document.dispatchEvent(new Event("visibilitychange")));
    await Promise.resolve();
    expect(apiMocks.controlMicTest).toHaveBeenLastCalledWith("discard");
  });

  it("discards an active sample when the selected devices become unavailable", async () => {
    await render(); await click("Test microphone"); await click("Record 8-second sample");
    await render(true, false);
    await Promise.resolve();
    expect(apiMocks.controlMicTest).toHaveBeenLastCalledWith("discard");
    expect(button("Test microphone").disabled).toBe(true);
  });

  it("does not overlap polls or let a delayed poll overwrite a later command", async () => {
    vi.useFakeTimers();
    let resolvePoll: ((status: typeof recording) => void) | undefined;
    apiMocks.getMicTestStatus.mockImplementation(() => new Promise<typeof recording>((resolve) => { resolvePoll = resolve; }));
    await render(); await click("Test microphone"); await click("Record 8-second sample");
    await act(async () => { await vi.advanceTimersByTimeAsync(250); });
    expect(apiMocks.getMicTestStatus).toHaveBeenCalledOnce();
    await act(async () => { await vi.advanceTimersByTimeAsync(2_000); });
    expect(apiMocks.getMicTestStatus).toHaveBeenCalledOnce();
    await click("Stop recording");
    expect(button("Play")).toBeTruthy();
    await act(async () => resolvePoll?.(recording));
    expect(button("Play")).toBeTruthy();
    expect(host.textContent).toContain("0:00 / 0:08");
  });

  it("offers retry after a device failure and retries the selected devices", async () => {
    apiMocks.startMicTest
      .mockRejectedValueOnce(new Error("selected microphone unavailable"))
      .mockResolvedValueOnce(recording);
    await render();
    await click("Test microphone");
    await click("Record 8-second sample");
    expect(host.querySelector('[role="alert"]')?.textContent).toContain("selected microphone unavailable");
    await click("Try again");
    expect(apiMocks.startMicTest).toHaveBeenLastCalledWith({
      inputId: "input-1", outputId: "output-1", denoise: { ...denoise, enabled: true },
    });
    expect(button("Stop recording")).toBeTruthy();
  });
});
