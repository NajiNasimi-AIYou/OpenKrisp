import { describe, expect, it } from "vitest";
import type { MeetingTranscriptSegment } from "./api";
import { deriveMeetingInsights } from "./meetingInsights";

const segment = (source: "you" | "remote", startMs: number, endMs: number, text = "words"): MeetingTranscriptSegment => ({ source, startMs, endMs, text });

describe("deriveMeetingInsights", () => {
  it("merges overlapping and adjacent intervals only within each source", () => {
    const result = deriveMeetingInsights({ durationMs: 1_000, you: true, remote: true }, [
      segment("you", 100, 300), segment("you", 250, 400), segment("you", 400, 500),
      segment("remote", 300, 600),
    ]);

    expect(result.tracks).toEqual([
      { source: "you", captured: true, talkMs: 400, share: 400 / 700 },
      { source: "remote", captured: true, talkMs: 300, share: 300 / 700 },
    ]);
  });

  it("keeps a captured silent track distinct from an unavailable track", () => {
    const result = deriveMeetingInsights({ durationMs: 1_000, you: true, remote: false }, [segment("you", 0, 200)]);

    expect(result.tracks).toEqual([
      { source: "you", captured: true, talkMs: 200, share: 1 },
      { source: "remote", captured: false, talkMs: 0, share: null },
    ]);
    expect(deriveMeetingInsights({ durationMs: 1_000, you: true, remote: true }, []).tracks.map(({ share }) => share)).toEqual([null, null]);
  });

  it("retains only bounded, nonblank original passages in stable start order", () => {
    const firstAtTen = segment("remote", 10, 20, "first");
    const secondAtTen = segment("you", 10, 15, "second");
    const result = deriveMeetingInsights({ durationMs: 100, you: true, remote: true }, [
      segment("you", -1, 4), segment("remote", 20, 101), segment("you", 30, 30),
      segment("remote", 40.5, 50), segment("you", 50, 60, "  "), firstAtTen, secondAtTen,
    ]);

    expect(result.passages).toEqual([firstAtTen, secondAtTen]);
    expect(result.tracks).toEqual([
      { source: "you", captured: true, talkMs: 5, share: 1 / 3 },
      { source: "remote", captured: true, talkMs: 10, share: 2 / 3 },
    ]);
  });

  it("does not infer intervals from an unsafe recording duration", () => {
    const result = deriveMeetingInsights({ durationMs: Number.POSITIVE_INFINITY, you: true, remote: true }, [segment("you", 0, 100)]);

    expect(result.passages).toEqual([]);
    expect(result.tracks).toEqual([
      { source: "you", captured: true, talkMs: 0, share: null },
      { source: "remote", captured: true, talkMs: 0, share: null },
    ]);
  });
});
