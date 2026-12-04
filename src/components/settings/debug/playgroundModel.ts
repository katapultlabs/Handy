// Pure logic of the Debug playground: where dictations and highlighted words
// sit in the text, how an edit moves them, and what the learner's report
// means in plain words. No React, no IPC.
import type { BenchPair, BenchReport, TraceChange } from "@/bindings";

/** Why Handy changed a word, as the trace names it. */
export type Why = "word" | "form" | "rule" | "sound" | "fuzzy" | "ai";

/** A highlighted change in the text, in UTF-16 offsets of the text. */
export interface Mark {
  key: string;
  start: number;
  end: number;
  heard: string;
  wrote: string;
  why: Why;
  /** Plays the arrival morph once. */
  fresh: boolean;
}

/** One dictation inserted into the text. */
export interface Segment {
  id: string;
  start: number;
  end: number;
  /** The text as inserted, trimmed. */
  original: string;
  language: string | null;
  /** The text last sent to the learner, so the same edit is sent once. */
  observed: string | null;
  /** What the model heard, before any correction. */
  heard: string;
  /** Where Handy changed `heard`, in UTF-16 offsets of `heard`. */
  heardMarks: HeardMark[];
}

/** A word Handy changed, marked where it sits in what the model heard. */
export interface HeardMark {
  start: number;
  end: number;
  /** What Handy wrote instead; empty when it removed the words. */
  wrote: string;
  why: Why;
}

/** One text edit: `[from, oldEnd)` became `[from, newEnd)`. */
export interface Edit {
  from: number;
  oldEnd: number;
  newEnd: number;
}

/** The smallest edit that turns `before` into `after`. */
export const findEdit = (before: string, after: string): Edit | null => {
  if (before === after) return null;
  let from = 0;
  const max = Math.min(before.length, after.length);
  while (from < max && before[from] === after[from]) from++;
  let tail = 0;
  while (
    tail < before.length - from &&
    tail < after.length - from &&
    before[before.length - 1 - tail] === after[after.length - 1 - tail]
  ) {
    tail++;
  }
  return {
    from,
    oldEnd: before.length - tail,
    newEnd: after.length - tail,
  };
};

/** Moves a position past an edit. Ends grow with typing at their edge. */
const move = (at: number, edit: Edit, isEnd: boolean): number => {
  const delta = edit.newEnd - edit.oldEnd;
  if (at < edit.from || (at === edit.from && !isEnd)) return at;
  if (at >= edit.oldEnd) return at + delta;
  return isEnd ? edit.newEnd : edit.from;
};

/** Marks after an edit: an edited word loses its mark, the rest move. */
export const moveMarks = (marks: Mark[], edit: Edit): Mark[] =>
  marks.flatMap((mark) => {
    const touched =
      edit.from < mark.end &&
      edit.oldEnd > mark.start &&
      // Typing right after or before a word leaves it alone.
      !(
        edit.from === edit.oldEnd &&
        (edit.from === mark.end || edit.from === mark.start)
      );
    const insideEmpty =
      mark.start === mark.end &&
      edit.from < mark.start &&
      edit.oldEnd > mark.start;
    if (touched || insideEmpty) return [];
    return [
      {
        ...mark,
        start: move(mark.start, edit, false),
        end: move(mark.end, edit, mark.start !== mark.end),
        fresh: false,
      },
    ];
  });

/**
 * Segments after an edit, and the ids of those the edit changed. With
 * `grow`, typing at a segment's end is part of it; a new dictation is not.
 */
export const moveSegments = (
  segments: Segment[],
  edit: Edit,
  grow = true,
): { segments: Segment[]; touched: string[] } => {
  const touched: string[] = [];
  const moved = segments.map((segment) => {
    const inside = grow
      ? edit.from <= segment.end && edit.oldEnd >= segment.start
      : edit.from < segment.end && edit.oldEnd > segment.start;
    if (inside) touched.push(segment.id);
    return {
      ...segment,
      start: move(segment.start, edit, false),
      end: move(segment.end, edit, grow),
    };
  });
  return { segments: moved, touched };
};

/** The text to insert at `at` so the dictation reads as its own words. */
export const spaced = (value: string, at: number, text: string): string => {
  const before = value.slice(0, at);
  const after = value.slice(at);
  const lead = before.length > 0 && !/\s$/.test(before) ? " " : "";
  const trail = after.length > 0 && !/^\s/.test(after) ? " " : "";
  return `${lead}${text}${trail}`;
};

const asWhy = (why: string): Why =>
  (["word", "form", "rule", "sound", "fuzzy", "ai"].includes(why)
    ? why
    : "rule") as Why;

/** Marks for a dictation placed at `offset` in the text. */
export const marksFor = (
  changes: TraceChange[],
  offset: number,
  segment: string,
): Mark[] =>
  changes.map((change, i) => ({
    key: `${segment}-${i}`,
    start: change.start + offset,
    end: change.end + offset,
    heard: change.heard,
    wrote: change.wrote,
    why: asWhy(change.why),
    fresh: true,
  }));

/**
 * Where each change sits in `heard`. Changes are spans of the written text,
 * in order; each one's heard words are found in `heard` after the previous
 * one, ignoring case. A change whose words can't be found (an AI rewrite
 * can reorder them) is left unmarked; an insertion has nothing to mark.
 */
export const heardMarksFor = (
  heard: string,
  changes: TraceChange[],
): HeardMark[] => {
  const lower = heard.toLowerCase();
  const out: HeardMark[] = [];
  let from = 0;
  for (const change of [...changes].sort((a, b) => a.start - b.start)) {
    const needle = change.heard.trim().toLowerCase();
    if (!needle) continue;
    const at = lower.indexOf(needle, from);
    if (at < 0) continue;
    out.push({
      start: at,
      end: at + needle.length,
      wrote: change.wrote,
      why: asWhy(change.why),
    });
    from = at + needle.length;
  }
  return out;
};

/** A run of the "What I said" view. */
export type RawPiece =
  | { kind: "typed"; text: string }
  | { kind: "heard"; id: string; text: string; marks: HeardMark[] };

/**
 * The box as the model heard it: each dictation still in the text shows
 * its heard words; what the person typed between dictations stays as is.
 * A dictation deleted from the text is gone here too.
 */
export const rawPieces = (value: string, segments: Segment[]): RawPiece[] => {
  const out: RawPiece[] = [];
  let at = 0;
  const sorted = [...segments].sort((a, b) => a.start - b.start);
  for (const segment of sorted) {
    if (segment.start < at || segment.end <= segment.start) continue;
    if (segment.end > value.length) continue;
    if (segment.start > at) {
      out.push({ kind: "typed", text: value.slice(at, segment.start) });
    }
    out.push({
      kind: "heard",
      id: segment.id,
      text: segment.heard,
      marks: segment.heardMarks,
    });
    at = segment.end;
  }
  if (at < value.length) out.push({ kind: "typed", text: value.slice(at) });
  return out;
};

/** One line of the activity feed. */
export type FeedKind =
  | "learned"
  | "undone"
  | "word"
  | "waiting"
  | "asking"
  | "answered"
  | "known"
  | "declined"
  | "reverted"
  | "ignored"
  | "off"
  | "kept";

export interface FeedItem {
  key: string;
  kind: FeedKind;
  /** i18n key of the sentence, under the playground's `feed`. */
  text: string;
  /** i18n key of the one-line reason, under `why`; none when obvious. */
  why?: string;
  values: Record<string, string | number>;
  entryId?: number;
  guardLanguage?: string | null;
}

const STILL_TYPING = new Set(["cut_start", "cut_end"]);
const FORMAT_ONLY = new Set([
  "punctuation_only",
  "sentence_case",
  "contraction",
]);
// Codes for a run that was not a fix at all: say nothing.
const SILENT = new Set(["unchanged", "empty", "artifact", "no_letters"]);

const WAITING_WHY: Record<string, string> = {
  acts_on_repeat: "twice",
  asks_on_repeat: "realWord",
  three_waiting: "realWord",
  one_question_per_dictation: "oneQuestion",
  put_back: "twice",
  waiting: "twice",
};

/** What one changed run means for the person, or nothing. */
const linesForPair = (pair: BenchPair, key: string): FeedItem[] => {
  const values = {
    from: pair.from ?? pair.wrong.trim(),
    to: pair.to ?? pair.right.trim(),
  };
  const base = { key, values, entryId: pair.entry_id ?? undefined };
  switch (pair.state) {
    case "active":
      if (pair.state_reason === "already_active") {
        return [{ ...base, kind: "known", text: "known" }];
      }
      return [
        {
          ...base,
          kind: "learned",
          text: "learned",
          why:
            pair.decision !== "act"
              ? undefined
              : pair.from_class === "phrase"
                ? "phrase"
                : pair.from_class === "not_a_word"
                  ? "notAWord"
                  : undefined,
        },
      ];
    case "noted":
      return [{ ...base, kind: "word", text: "word", why: "spelling" }];
    case "ask":
      return [
        {
          ...base,
          kind: "asking",
          text: "asking",
          why: "asking",
          guardLanguage: pair.notice?.guard_language ?? null,
        },
      ];
    case "held":
    case "held_ask":
      return [
        {
          ...base,
          kind: "waiting",
          text: "waiting",
          why:
            pair.decision === "hold" &&
            (pair.from_class === "phrase" || pair.from_class === "not_a_word")
              ? "notDone"
              : pair.state_reason === "case_only"
                ? "caseOnly"
                : (WAITING_WHY[pair.state_reason] ?? "twice"),
        },
      ];
    case "proposed":
    case "offer":
      return [{ ...base, kind: "waiting", text: "askedBefore" }];
    case "rejected":
      return [{ ...base, kind: "declined", text: "declined" }];
    case "expired":
      return [{ ...base, kind: "declined", text: "expired" }];
    default: {
      const reason = pair.state_reason;
      if (SILENT.has(reason) || reason === "undoes_rule") return [];
      if (STILL_TYPING.has(reason)) {
        return [{ ...base, kind: "ignored", text: "stillTyping", why: "cut" }];
      }
      if (FORMAT_ONLY.has(reason)) {
        return [{ ...base, kind: "ignored", text: "formatOnly" }];
      }
      if (reason === "capture_limit") {
        return [{ ...base, kind: "ignored", text: "tooMany" }];
      }
      return [{ ...base, kind: "ignored", text: "rewording", why: "wording" }];
    }
  }
};

/** The feed lines for one learner report, in reading order. */
export const feedFor = (report: BenchReport, key: string): FeedItem[] => {
  if (report.learning_off) {
    return [{ key: `${key}-off`, kind: "off", text: "off", values: {} }];
  }
  const lines: FeedItem[] = report.reverted.map((revert, i) => ({
    key: `${key}-r${i}`,
    kind: "reverted",
    text: "reverted",
    values: { from: revert.heard, to: revert.output },
  }));
  report.pairs.forEach((pair, i) => {
    lines.push(...linesForPair(pair, `${key}-${i}`));
  });
  // A word added with no pair of its own still deserves a line.
  for (const word of report.words_added) {
    const said = lines.some((line) => line.values.to === word);
    if (!said) {
      lines.push({
        key: `${key}-w-${word}`,
        kind: "word",
        text: "word",
        values: { from: word, to: word },
      });
    }
  }
  return lines;
};
