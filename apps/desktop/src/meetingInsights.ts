import type { MeetingRecordingSummary, MeetingTranscriptSegment } from "./api";

type Source = "you" | "remote";

interface Interval {
  startMs: number;
  endMs: number;
}

function isSafeDuration(value: unknown): value is number {
  return typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
}

function isSource(value: unknown): value is Source {
  return value === "you" || value === "remote";
}

function isBoundedPassage(segment: MeetingTranscriptSegment, durationMs: number): boolean {
  return isSource(segment.source)
    && typeof segment.text === "string"
    && segment.text.trim().length > 0
    && Number.isSafeInteger(segment.startMs)
    && Number.isSafeInteger(segment.endMs)
    && segment.startMs >= 0
    && segment.startMs < segment.endMs
    && segment.endMs <= durationMs;
}

function mergedDuration(intervals: readonly Interval[]): number {
  if (intervals.length === 0) return 0;

  const ordered = [...intervals].sort((left, right) => left.startMs - right.startMs || left.endMs - right.endMs);
  let total = 0;
  let startMs = ordered[0]!.startMs;
  let endMs = ordered[0]!.endMs;

  for (const interval of ordered.slice(1)) {
    if (interval.startMs <= endMs) {
      endMs = Math.max(endMs, interval.endMs);
      continue;
    }
    total += endMs - startMs;
    startMs = interval.startMs;
    endMs = interval.endMs;
  }
  return total + endMs - startMs;
}

/**
 * Derives local, transcript-only meeting metrics. A passage is retained only
 * when its original timestamps are safe, non-empty, and playable in the
 * recording; malformed transcript input never creates inferred time ranges.
 */
export function deriveMeetingInsights(
  recording: Pick<MeetingRecordingSummary, "durationMs" | "you" | "remote">,
  segments: readonly MeetingTranscriptSegment[],
): {
  tracks: { source: Source; captured: boolean; talkMs: number; share: number | null }[];
  passages: MeetingTranscriptSegment[];
} {
  const durationMs = isSafeDuration(recording.durationMs) ? recording.durationMs : null;
  const captured: Record<Source, boolean> = { you: recording.you === true, remote: recording.remote === true };
  const intervals: Record<Source, Interval[]> = { you: [], remote: [] };
  const retained = durationMs === null ? [] : segments.flatMap((segment, index) => {
    if (!isBoundedPassage(segment, durationMs) || !captured[segment.source]) return [];
    intervals[segment.source].push({ startMs: segment.startMs, endMs: segment.endMs });
    return [{ segment, index }];
  });
  const passages = retained
    .sort((left, right) => left.segment.startMs - right.segment.startMs || left.index - right.index)
    .map(({ segment }) => segment);
  const talkMs: Record<Source, number> = {
    you: mergedDuration(intervals.you),
    remote: mergedDuration(intervals.remote),
  };
  const totalTalkMs = talkMs.you + talkMs.remote;

  return {
    tracks: (["you", "remote"] as const).map((source) => ({
      source,
      captured: captured[source],
      talkMs: talkMs[source],
      share: !captured[source] || totalTalkMs === 0 ? null : talkMs[source] / totalTalkMs,
    })),
    passages,
  };
}
