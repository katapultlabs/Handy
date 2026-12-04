import React, {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useTranslation } from "react-i18next";
import { X } from "lucide-react";
import {
  commands,
  events,
  type BenchSnapshot,
  type DictationTrace,
  type Result,
  type WordReplacement,
} from "@/bindings";
import { useSettings } from "@/hooks/useSettings";
import { useSettingsStore } from "@/stores/settingsStore";
import { languageName } from "@/lib/constants/languages";
import { sameTerm } from "@/lib/wordReplacements";
import { Button } from "../../ui/Button";
import {
  feedFor,
  findEdit,
  heardMarksFor,
  marksFor,
  moveMarks,
  moveSegments,
  rawPieces,
  spaced,
  type Edit,
  type FeedItem,
  type Mark,
  type Segment,
} from "./playgroundModel";
import "./Playground.css";

// The Debug playground: dictate into a text box, see what Handy changed,
// fix it, and watch the learner react. It runs on the practice copy in
// src-tauri/src/dictionary_bench.rs. Only "Keep what it learned" writes
// real settings.

const unwrap = <T,>(result: Result<T, string>): T => {
  if (result.status === "error") throw new Error(result.error);
  return result.data;
};

/** How long a pause in typing counts as "done with this fix". */
const IDLE_MS = 1500;
/** How often the box renews playground mode while it has focus. */
const RENEW_MS = 5000;

type Close = "next_dictation" | "focus_change" | "idle";
/** "wrote": the editable text Handy wrote. "heard": what the model heard. */
type View = "wrote" | "heard";

interface Pending {
  id: string;
  at: number;
  selEnd: number;
  insertion: string;
  lead: number;
  text: string;
  changes: DictationTrace["changes"];
  language: string | null;
  heard: string;
}

interface Tip {
  mark: Mark;
  left: number;
  top: number;
  /** Near the top edge the tip opens below the word. */
  below: boolean;
}

const ruleKey = (rule: WordReplacement) =>
  `${rule.from.toLowerCase()}→${rule.to}→${rule.language ?? ""}`;

export const Playground: React.FC = () => {
  const { t, i18n } = useTranslation();
  const p = "settings.debug.playground";
  const { getSetting } = useSettings();
  const realWords = getSetting("custom_words") ?? [];
  const realRules = getSetting("word_replacements") ?? [];

  const boxRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const layerRef = useRef<HTMLDivElement>(null);
  const [value, setValue] = useState("");
  const valueRef = useRef("");
  const [marks, setMarks] = useState<Mark[]>([]);
  const marksRef = useRef<Mark[]>([]);
  const segmentsRef = useRef<Segment[]>([]);
  const [segments, setSegments] = useState<Segment[]>([]);
  const [view, setView] = useState<View>("wrote");
  const pendingRef = useRef<Pending | null>(null);
  const idleRef = useRef<number | undefined>(undefined);
  const counterRef = useRef(0);
  const seenRef = useRef(new Set<string>());
  const chipsSeenRef = useRef<Set<string> | null>(null);
  const [feed, setFeed] = useState<FeedItem[]>([]);
  const [openWhy, setOpenWhy] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<BenchSnapshot | null>(null);
  const [fresh, setFresh] = useState<Set<string>>(new Set());
  const [focused, setFocused] = useState(false);
  const [hoverKey, setHoverKey] = useState<string | null>(null);
  const [caretKey, setCaretKey] = useState<string | null>(null);
  const [tip, setTip] = useState<Tip | null>(null);
  const [confirmKeep, setConfirmKeep] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const setMarksBoth = (next: Mark[]) => {
    marksRef.current = next;
    setMarks(next);
  };

  const setSegmentsBoth = (next: Segment[]) => {
    segmentsRef.current = next;
    setSegments(next);
  };

  // A chip that was not there before pulses in once.
  const showSnapshot = useCallback((next: BenchSnapshot) => {
    const ids = [
      ...next.custom_words.map((word) => `w:${word}`),
      ...next.word_replacements.map((rule) => `r:${ruleKey(rule)}`),
    ];
    const before = chipsSeenRef.current;
    if (before) {
      const added = ids.filter((id) => !before.has(id));
      if (added.length > 0) setFresh(new Set(added));
    }
    chipsSeenRef.current = new Set(ids);
    setSnapshot(next);
  }, []);

  const fail = (err: unknown) =>
    setError(err instanceof Error ? err.message : String(err));

  const startOver = useCallback(async () => {
    try {
      chipsSeenRef.current = null;
      showSnapshot(unwrap(await commands.benchReset("playground", true)));
      window.clearTimeout(idleRef.current);
      setSegmentsBoth([]);
      setView("wrote");
      seenRef.current = new Set();
      pendingRef.current = null;
      valueRef.current = "";
      setValue("");
      setMarksBoth([]);
      setFeed([]);
      setConfirmKeep(false);
      setError(null);
    } catch (err) {
      fail(err);
    }
  }, [showSnapshot]);

  // A fresh practice copy of the real list each time the playground opens.
  useEffect(() => {
    void startOver();
  }, [startOver]);

  /** Sends every segment the person changed to the learner. */
  const observe = useCallback(
    async (close: Close) => {
      window.clearTimeout(idleRef.current);
      const text = valueRef.current;
      for (const segment of segmentsRef.current) {
        const current = text.slice(segment.start, segment.end).trim();
        if (!current || current === (segment.observed ?? segment.original)) {
          continue;
        }
        segment.observed = current;
        try {
          const report = unwrap(
            await commands.benchObserve(
              "playground",
              segment.original,
              current,
              "capture",
              segment.id,
              segment.language,
              close,
            ),
          );
          const lines = feedFor(report, `${segment.id}-${Date.now()}`).filter(
            (line) => {
              const sig = `${segment.id}|${line.kind}|${line.values.from}|${line.values.to}`;
              if (seenRef.current.has(sig)) return false;
              seenRef.current.add(sig);
              return true;
            },
          );
          if (lines.length > 0) setFeed((old) => [...lines, ...old]);
          showSnapshot(unwrap(await commands.benchState("playground")));
        } catch (err) {
          fail(err);
        }
      }
    },
    [showSnapshot],
  );

  /** Puts a dictation at the caret, as if Handy had pasted it there. */
  const insert = useCallback(
    (
      text: string,
      changes: DictationTrace["changes"],
      language: string | null,
      heard: string,
    ) => {
      const input = inputRef.current;
      if (!input) return;
      const current = valueRef.current;
      const at = input.selectionStart ?? current.length;
      const selEnd = input.selectionEnd ?? at;
      const insertion = spaced(
        current.slice(0, at) + current.slice(selEnd),
        at,
        text,
      );
      counterRef.current += 1;
      pendingRef.current = {
        id: `playground-${counterRef.current}`,
        at,
        selEnd,
        insertion,
        lead: insertion.startsWith(" ") && text[0] !== " " ? 1 : 0,
        text,
        changes,
        language,
        heard,
      };
      // A new dictation shows where it landed, in the editable text.
      setView("wrote");
      input.readOnly = false;
      input.focus();
      // insertText keeps the box's own undo history.
      const inserted = document.execCommand("insertText", false, insertion);
      if (!inserted) {
        input.setRangeText(insertion, at, selEnd, "end");
        onText(input.value);
      }
    },
    // onText only reads refs.
    [],
  );

  const onText = (next: string) => {
    const before = valueRef.current;
    const pending = pendingRef.current;
    pendingRef.current = null;
    const expected =
      pending &&
      before.slice(0, pending.at) +
        pending.insertion +
        before.slice(pending.selEnd);
    let edit: Edit | null;
    if (pending && next === expected) {
      edit = {
        from: pending.at,
        oldEnd: pending.selEnd,
        newEnd: pending.at + pending.insertion.length,
      };
    } else {
      edit = findEdit(before, next);
    }
    valueRef.current = next;
    setValue(next);
    if (!edit) return;

    let nextMarks = moveMarks(marksRef.current, edit);
    if (pending && next === expected) {
      const { segments } = moveSegments(segmentsRef.current, edit, false);
      const start = pending.at + pending.lead;
      setSegmentsBoth([
        ...segments,
        {
          id: pending.id,
          start,
          end: start + pending.text.length,
          original: pending.text.trim(),
          language: pending.language,
          observed: null,
          heard: pending.heard || pending.text,
          heardMarks: pending.heard
            ? heardMarksFor(pending.heard, pending.changes)
            : [],
        },
      ]);
      nextMarks = [
        ...nextMarks,
        ...marksFor(pending.changes, start, pending.id),
      ];
      setMarksBoth(nextMarks);
      return;
    }
    const { segments, touched } = moveSegments(segmentsRef.current, edit);
    setSegmentsBoth(segments);
    setMarksBoth(nextMarks);
    if (touched.length > 0) {
      window.clearTimeout(idleRef.current);
      idleRef.current = window.setTimeout(() => void observe("idle"), IDLE_MS);
    }
  };

  // A finished dictation, sent here instead of being pasted.
  useEffect(() => {
    const unlisten = events.dictationTrace.listen(async ({ payload }) => {
      // The next dictation closes any fix in progress.
      await observe("next_dictation");
      let text = payload.text;
      let changes = payload.changes;
      // Show the practice copy's rules. An AI rewrite can't be redone, so
      // its text shows as it came.
      if (!payload.ai && payload.heard) {
        try {
          const shown = unwrap(
            await commands.benchApplyTraced(
              "playground",
              payload.heard,
              payload.language,
            ),
          );
          text = shown.text;
          changes = shown.changes;
        } catch (err) {
          fail(err);
        }
      }
      if (text) insert(text, changes, payload.language, payload.heard);
    });
    return () => {
      void unlisten.then((stop) => stop());
    };
  }, [observe, insert]);

  // Playground mode: dictations land here only while the box has focus.
  // The lease is renewed while focused and ends on blur, hide, or unmount.
  // A missed blur cannot keep it: each renewal checks that the window has
  // focus and shows, and the backend checks focus and debug mode again.
  useEffect(() => {
    if (!focused) return;
    void commands.playgroundSetActive(true);
    const renew = window.setInterval(() => {
      const visible = document.hasFocus() && !document.hidden;
      void commands.playgroundSetActive(visible);
    }, RENEW_MS);
    const onHide = () => {
      if (document.hidden) void commands.playgroundSetActive(false);
    };
    document.addEventListener("visibilitychange", onHide);
    return () => {
      window.clearInterval(renew);
      document.removeEventListener("visibilitychange", onHide);
      void commands.playgroundSetActive(false);
    };
  }, [focused]);

  useEffect(() => () => window.clearTimeout(idleRef.current), []);

  // The box grows with its text, so the highlight layer never scrolls.
  useLayoutEffect(() => {
    const input = inputRef.current;
    if (!input) return;
    input.style.height = "auto";
    input.style.height = `${input.scrollHeight}px`;
  }, [value]);

  const markByKey = (key: string | null) =>
    key ? (marksRef.current.find((mark) => mark.key === key) ?? null) : null;

  // The tooltip follows the hovered word, or the word the caret is in.
  const tipKey = hoverKey ?? caretKey;
  useLayoutEffect(() => {
    const mark = markByKey(tipKey);
    const layer = layerRef.current;
    const box = boxRef.current;
    if (!mark || !layer || !box) {
      setTip(null);
      return;
    }
    const el = layer.querySelector<HTMLElement>(
      `[data-mark="${CSS.escape(mark.key)}"]`,
    );
    if (!el) {
      setTip(null);
      return;
    }
    const r = el.getBoundingClientRect();
    const b = box.getBoundingClientRect();
    // Near the top of the sheet the tip would cover the heading: open below.
    const below = r.top - b.top < 56;
    setTip({
      mark,
      left: r.left - b.left + r.width / 2,
      top: below ? r.bottom - b.top : r.top - b.top,
      below,
    });
    // marks is read through the ref; re-run when it changes.
  }, [tipKey, marks]);

  const onPointer = (e: React.MouseEvent) => {
    const hit = document
      .elementsFromPoint(e.clientX, e.clientY)
      .find((el) => el instanceof HTMLElement && el.dataset.mark);
    setHoverKey((hit as HTMLElement | undefined)?.dataset.mark ?? null);
  };

  const onCaret = () => {
    const input = inputRef.current;
    if (!input) return;
    const at = input.selectionStart;
    const mark = marksRef.current.find(
      (m) => m.start <= at && at <= m.end && input.selectionEnd === at,
    );
    setCaretKey(mark?.key ?? null);
  };

  const act = async (
    item: FeedItem,
    action: "accept" | "reject" | "undo" | "accept_in_language",
  ) => {
    if (item.entryId == null) return;
    try {
      showSnapshot(
        unwrap(await commands.benchAct("playground", item.entryId, action)),
      );
      const done: Partial<FeedItem> =
        action === "undo"
          ? { kind: "undone", text: "undone", why: undefined }
          : action === "reject"
            ? { kind: "answered", text: "dismissed", why: undefined }
            : { kind: "answered", text: "accepted", why: undefined };
      setFeed((old) =>
        old.map((line) =>
          line.key === item.key ? { ...line, ...done } : line,
        ),
      );
    } catch (err) {
      fail(err);
    }
  };

  const removeWord = async (word: string) => {
    try {
      showSnapshot(unwrap(await commands.benchRemoveWord("playground", word)));
    } catch (err) {
      fail(err);
    }
  };

  const removeRule = async (rule: WordReplacement) => {
    try {
      showSnapshot(unwrap(await commands.benchRemoveRule("playground", rule)));
    } catch (err) {
      fail(err);
    }
  };

  const words = snapshot?.custom_words ?? [];
  const rules = snapshot?.word_replacements ?? [];
  const newWords = words.filter(
    (word) => !realWords.some((real) => sameTerm(real, word)),
  );
  const newRules = rules.filter(
    (rule) =>
      !realRules.some(
        (real) =>
          real.from.toLowerCase() === rule.from.toLowerCase() &&
          real.to === rule.to &&
          (real.language ?? null) === (rule.language ?? null),
      ),
  );
  const newCount = newWords.length + newRules.length;

  const keep = async () => {
    try {
      const kept = unwrap(await commands.benchKeep());
      await useSettingsStore.getState().refreshSettings();
      setConfirmKeep(false);
      setFeed((old) => [
        {
          key: `kept-${Date.now()}`,
          kind: "kept",
          text: "kept",
          values: { count: kept.words.length + kept.rules.length },
        },
        ...old,
      ]);
    } catch (err) {
      fail(err);
    }
  };

  // The text, with each change wrapped so it can glow.
  const layer = useMemo(() => {
    const sorted = [...marks].sort((a, b) => a.start - b.start);
    const out: React.ReactNode[] = [];
    let at = 0;
    for (const mark of sorted) {
      if (mark.start < at || mark.end > value.length) continue;
      out.push(value.slice(at, mark.start));
      const hot = mark.key === tipKey;
      if (mark.start === mark.end) {
        out.push(
          <span
            key={mark.key}
            data-mark={mark.key}
            data-why={mark.why}
            className={`pg-gap${hot ? " is-hot" : ""}`}
          />,
        );
      } else {
        out.push(
          <span
            key={mark.key}
            data-mark={mark.key}
            data-why={mark.why}
            data-heard={mark.heard}
            className={`pg-mark${mark.fresh ? " is-fresh" : ""}${hot ? " is-hot" : ""}`}
          >
            {value.slice(mark.start, mark.end)}
          </span>,
        );
      }
      at = mark.end;
    }
    out.push(value.slice(at));
    // A trailing line break needs a character to take up its line.
    out.push("​");
    return out;
  }, [marks, value, tipKey]);

  // "What I said": each dictation as the model heard it, with the words
  // Handy changed marked, so a word it missed stands out by having none.
  // Built in both views, so switching back can fade it out.
  const raw = useMemo(() => {
    return rawPieces(value, segments).map((piece, i) => {
      if (piece.kind === "typed") return piece.text;
      const out: React.ReactNode[] = [];
      let at = 0;
      for (const mark of piece.marks) {
        if (mark.start < at) continue;
        out.push(piece.text.slice(at, mark.start));
        out.push(
          <mark
            key={`${piece.id}-${mark.start}`}
            className="pg-heard"
            data-why={mark.why}
            data-removed={mark.wrote ? undefined : ""}
            title={
              mark.wrote
                ? t(`${p}.view.became`, { wrote: mark.wrote })
                : t(`${p}.view.removed`)
            }
          >
            {piece.text.slice(mark.start, mark.end)}
          </mark>,
        );
        at = mark.end;
      }
      out.push(piece.text.slice(at));
      return (
        <span key={`${piece.id}-${i}`} data-heard-segment={piece.id}>
          {out}
        </span>
      );
    });
  }, [value, segments, t]);

  const showView = (next: View) => {
    setView(next);
    setHoverKey(null);
    setCaretKey(null);
    // Back to the text Handy wrote: the caret goes back into it.
    if (next === "wrote") {
      window.requestAnimationFrame(() => inputRef.current?.focus());
    }
  };

  const tipId = "playground-tip";
  const languageOf = (code: string | null | undefined) =>
    code ? languageName(code, i18n.language) : "";

  return (
    <div className="pg" data-testid="playground">
      <div
        ref={boxRef}
        className={`pg-sheet${focused ? " is-listening" : ""}`}
        data-view={view}
        onMouseLeave={() => setHoverKey(null)}
      >
        <div ref={layerRef} className="pg-layer" aria-hidden="true">
          {layer}
        </div>
        <div
          className="pg-raw"
          data-testid="playground-heard"
          aria-hidden={view !== "heard"}
          aria-label={t(`${p}.view.heard`)}
          role="document"
        >
          {raw}
          {"\u200b"}
        </div>
        <textarea
          ref={inputRef}
          className="pg-input"
          value={value}
          rows={4}
          spellCheck={false}
          placeholder={t(`${p}.placeholder`)}
          aria-label={t(`${p}.label`)}
          aria-describedby={tip ? tipId : undefined}
          aria-hidden={view === "heard"}
          tabIndex={view === "heard" ? -1 : undefined}
          readOnly={view === "heard"}
          onChange={(e) => onText(e.target.value)}
          onFocus={() => setFocused(true)}
          onBlur={() => {
            setFocused(false);
            setCaretKey(null);
            void observe("focus_change");
          }}
          onMouseMove={onPointer}
          onSelect={onCaret}
          onKeyUp={onCaret}
        />
        {tip && view === "wrote" && (
          <div
            id={tipId}
            role="tooltip"
            className={`pg-tip${tip.below ? " is-below" : ""}`}
            style={{ left: tip.left, top: tip.top }}
          >
            {tip.mark.wrote ? (
              <span className="pg-tip-pair">
                <s>{tip.mark.heard}</s>
                <span aria-hidden="true">→</span>
                <b>{tip.mark.wrote}</b>
              </span>
            ) : (
              <span className="pg-tip-pair">
                {t(`${p}.tip.removed`, { heard: tip.mark.heard })}
              </span>
            )}
            <span className="pg-tip-why">
              {t(`${p}.tip.${tip.mark.why}`, { word: tip.mark.wrote })}
            </span>
          </div>
        )}
        {segments.length > 0 && (
          <div
            className="pg-view"
            role="group"
            aria-label={t(`${p}.view.label`)}
          >
            {(["heard", "wrote"] as const).map((option) => (
              <button
                key={option}
                type="button"
                aria-pressed={view === option}
                // Keeps the box's focus (and the dictation lease) on a click.
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => showView(option)}
              >
                {t(`${p}.view.${option}`)}
              </button>
            ))}
          </div>
        )}
        <div className="pg-status" aria-live="polite">
          <span className="pg-dot" aria-hidden="true" />
          {focused ? t(`${p}.listening`) : t(`${p}.idle`)}
        </div>
      </div>

      {snapshot && !snapshot.learning_enabled && (
        <p className="pg-note">{t(`${p}.learningOff`)}</p>
      )}

      {(words.length > 0 || rules.length > 0) && (
        <div className="pg-words" aria-label={t(`${p}.yourWords`)} role="list">
          <span className="pg-words-title">{t(`${p}.yourWords`)}</span>
          {words.map((word) => (
            <span
              role="listitem"
              key={`w:${word}`}
              className={`pg-chip${newWords.includes(word) ? " is-new" : ""}${fresh.has(`w:${word}`) ? " is-fresh" : ""}`}
            >
              {word}
              <button
                type="button"
                onClick={() => void removeWord(word)}
                aria-label={t(`${p}.remove`, { item: word })}
              >
                <X size={12} />
              </button>
            </span>
          ))}
          {rules.map((rule) => {
            const id = `r:${ruleKey(rule)}`;
            const label = rule.to
              ? `${rule.from} → ${rule.to}`
              : t(`${p}.removes`, { word: rule.from });
            return (
              <span
                role="listitem"
                key={id}
                className={`pg-chip is-rule${newRules.includes(rule) ? " is-new" : ""}${fresh.has(id) ? " is-fresh" : ""}`}
              >
                {label}
                <button
                  type="button"
                  onClick={() => void removeRule(rule)}
                  aria-label={t(`${p}.remove`, { item: label })}
                >
                  <X size={12} />
                </button>
              </span>
            );
          })}
        </div>
      )}

      {feed.length > 0 && (
        <ol
          className="pg-feed"
          aria-label={t(`${p}.activity`)}
          aria-live="polite"
        >
          {feed.map((item) => (
            <li key={item.key} className="pg-line" data-kind={item.kind}>
              <span className="pg-line-dot" aria-hidden="true" />
              <div className="pg-line-body">
                <div className="pg-line-row">
                  <span>{t(`${p}.feed.${item.text}`, item.values)}</span>
                  {item.why && (
                    <button
                      type="button"
                      className="pg-link"
                      aria-expanded={openWhy === item.key}
                      onClick={() =>
                        setOpenWhy((open) =>
                          open === item.key ? null : item.key,
                        )
                      }
                    >
                      {t(`${p}.whyLink`)}
                    </button>
                  )}
                  {item.kind === "learned" && item.entryId != null && (
                    <button
                      type="button"
                      className="pg-link"
                      onClick={() => void act(item, "undo")}
                    >
                      {t(`${p}.undo`)}
                    </button>
                  )}
                </div>
                {item.kind === "asking" && (
                  <div className="pg-choices">
                    <Button
                      size="sm"
                      variant="primary-soft"
                      onClick={() => void act(item, "accept")}
                    >
                      {t(`${p}.accept`)}
                    </Button>
                    {item.guardLanguage && (
                      <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => void act(item, "accept_in_language")}
                      >
                        {t(`${p}.acceptIn`, {
                          language: languageOf(item.guardLanguage),
                        })}
                      </Button>
                    )}
                    <Button
                      size="sm"
                      variant="ghost"
                      onClick={() => void act(item, "reject")}
                    >
                      {t(`${p}.ignore`)}
                    </Button>
                  </div>
                )}
                {item.why && openWhy === item.key && (
                  <p className="pg-why">
                    {t(`${p}.why.${item.why}`, item.values)}
                  </p>
                )}
              </div>
            </li>
          ))}
        </ol>
      )}

      {error && <p className="pg-error">{error}</p>}

      <div className="pg-actions">
        {confirmKeep ? (
          <>
            <span className="pg-confirm">
              {t(`${p}.keepConfirm`, { count: newCount })}
            </span>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => setConfirmKeep(false)}
            >
              {t(`${p}.cancel`)}
            </Button>
            <Button size="sm" variant="primary" onClick={() => void keep()}>
              {t(`${p}.keepYes`)}
            </Button>
          </>
        ) : (
          <>
            <Button size="sm" variant="ghost" onClick={() => void startOver()}>
              {t(`${p}.startOver`)}
            </Button>
            <Button
              size="sm"
              variant="secondary"
              disabled={newCount === 0}
              onClick={() => setConfirmKeep(true)}
            >
              {t(`${p}.keep`)}
            </Button>
          </>
        )}
      </div>
    </div>
  );
};
