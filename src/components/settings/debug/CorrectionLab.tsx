import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  commands,
  type BenchNotice,
  type BenchPair,
  type BenchReport,
  type BenchSnapshot,
  type Result,
  type WordReplacement,
} from "@/bindings";
import { Button } from "../../ui/Button";
import { Input } from "../../ui/Input";
import { Textarea } from "../../ui/Textarea";

// Debug-mode Correction Lab: drives the learner's sandbox
// (src-tauri/src/dictionary_bench.rs). It never calls a command that reads
// or writes the real Dictionary or settings, apart from bench_reset's copy.

type Source = "history" | "capture" | "fuzzy";
type Close = "next_dictation" | "focus_change" | "idle";
type Action = "accept" | "reject" | "undo" | "accept_in_language";

const SOURCES: Source[] = ["history", "capture", "fuzzy"];
const CLOSES: Close[] = ["next_dictation", "focus_change", "idle"];

/** Sample dictations, not UI text: they fill the inputs as typed speech. */
const PRESETS: {
  id: string;
  original: string;
  corrected: string;
  language: string;
}[] = [
  {
    id: "name",
    original: "we shipped the catapult build today",
    corrected: "we shipped the Katapult build today",
    language: "en",
  },
  {
    id: "truncation",
    original: "Something went wrong with the build",
    corrected: "omething went wrong with the build",
    language: "en",
  },
  {
    id: "rewording",
    original: "I think we should ship it",
    corrected: "we should ship it",
    language: "en",
  },
  {
    id: "commonWord",
    original: "hablamos con Marta mañana",
    corrected: "hablamos Con Marta mañana",
    language: "es",
  },
  {
    id: "casing",
    original: "the meeting is in cerritos",
    corrected: "the meeting is in Cerritos",
    language: "en",
  },
  {
    id: "phraseName",
    original: "open the super base console",
    corrected: "open the Supabase console",
    language: "en",
  },
  {
    id: "wording",
    original: "we deploy the service",
    corrected: "we deployed the service",
    language: "en",
  },
  {
    id: "realWordName",
    original: "talk to con soon",
    corrected: "talk to Kon soon",
    language: "en",
  },
];

const STATE_TONE: Record<string, string> = {
  dropped: "bg-wash text-ink-3 border-line",
  noted: "bg-plum-faint text-text border-line",
  held: "bg-wash text-ink-2 border-line",
  held_ask: "bg-wash text-ink-2 border-line",
  offer: "bg-plum-faint text-text border-line-strong",
  proposed: "bg-wash text-ink-2 border-line-strong",
  ask: "bg-warning-wash text-warning border-warning",
  active: "bg-moss-wash text-moss border-moss",
  rejected: "bg-error-wash text-error border-error",
  expired: "bg-wash text-ink-3 border-line",
};

/** What the person sees: anything but "nothing" is noise unless wanted. */
const SEES_TONE: Record<string, string> = {
  nothing: "text-ink-3",
  pill: "text-moss",
  question: "text-warning",
  suggestion: "text-warning",
  offer: "text-ink-2",
};

const languageName = (code: string, uiLanguage: string): string => {
  try {
    const names = new Intl.DisplayNames([uiLanguage, "en"], {
      type: "language",
    });
    return names.of(code) ?? code;
  } catch {
    return code;
  }
};

/** Marks each output word that the exact tier wrote. */
const changedWords = (input: string, output: string) => {
  const a = input.split(/(\s+)/);
  const b = output.split(/(\s+)/);
  const lcs: number[][] = Array.from({ length: a.length + 1 }, () =>
    new Array<number>(b.length + 1).fill(0),
  );
  for (let i = a.length - 1; i >= 0; i--) {
    for (let j = b.length - 1; j >= 0; j--) {
      lcs[i][j] =
        a[i] === b[j]
          ? lcs[i + 1][j + 1] + 1
          : Math.max(lcs[i + 1][j], lcs[i][j + 1]);
    }
  }
  const out: { text: string; changed: boolean }[] = [];
  let i = 0;
  let j = 0;
  while (j < b.length) {
    if (i < a.length && a[i] === b[j]) {
      out.push({ text: b[j], changed: false });
      i++;
      j++;
    } else if (i < a.length && lcs[i + 1][j] >= lcs[i][j + 1]) {
      i++;
    } else {
      out.push({ text: b[j], changed: b[j].trim() !== "" });
      j++;
    }
  }
  return out;
};

const unwrap = <T,>(result: Result<T, string>): T => {
  if (result.status === "error") throw new Error(result.error);
  return result.data;
};

const Label: React.FC<{ children: React.ReactNode; htmlFor?: string }> = ({
  children,
  htmlFor,
}) => (
  <label
    htmlFor={htmlFor}
    className="block text-xs font-medium text-ink-3 uppercase tracking-wide mb-1"
  >
    {children}
  </label>
);

const Segmented = <T extends string>({
  label,
  options,
  value,
  onChange,
  name,
}: {
  label: string;
  options: { value: T; label: string }[];
  value: T;
  onChange: (value: T) => void;
  name: string;
}) => (
  <div role="radiogroup" aria-label={label} className="flex gap-1">
    {options.map((option) => (
      <button
        key={option.value}
        type="button"
        role="radio"
        name={name}
        aria-checked={value === option.value}
        onClick={() => onChange(option.value)}
        className={`px-2 py-1 text-xs rounded-md border cursor-pointer ${
          value === option.value
            ? "bg-logo-primary/20 border-logo-primary text-text"
            : "bg-wash border-line text-ink-2 hover:border-line-strong"
        }`}
      >
        {option.label}
      </button>
    ))}
  </div>
);

const StateChip: React.FC<{ state: string }> = ({ state }) => {
  const { t } = useTranslation();
  return (
    <span
      data-state={state}
      className={`inline-block px-2 py-0.5 text-xs rounded-full border ${
        STATE_TONE[state] ?? STATE_TONE.dropped
      }`}
    >
      {t(`settings.debug.correctionLab.states.${state}`, state)}
    </span>
  );
};

const NoticePreview: React.FC<{ notice: BenchNotice }> = ({ notice }) => {
  const { t, i18n } = useTranslation();
  const vars = { wrong: notice.wrong, right: notice.right };
  if (notice.kind === "learned") {
    return (
      <div className="text-sm" data-testid="notice-preview">
        {t("overlay.autoLearned", vars)}
        <span className="ms-2 text-xs text-ink-3">{t("overlay.autoUndo")}</span>
      </div>
    );
  }
  return (
    <div className="text-sm" data-testid="notice-preview">
      {t("overlay.correctionQuestion", vars)}
      {notice.guard_language && (
        <span className="ms-2 text-xs text-ink-3">
          {t("overlay.correctionInLanguage", {
            language: languageName(notice.guard_language, i18n.language),
          })}
        </span>
      )}
    </div>
  );
};

const RuleList: React.FC<{ rules: WordReplacement[] }> = ({ rules }) => {
  const { t } = useTranslation();
  if (rules.length === 0) {
    return (
      <span className="text-xs text-ink-3">
        {t("settings.debug.correctionLab.none")}
      </span>
    );
  }
  return (
    <ul className="text-xs space-y-0.5">
      {rules.map((rule) => (
        <li key={`${rule.from}\u001f${rule.to}\u001f${rule.language ?? ""}`}>
          <span className={`font-mono ${rule.match_case ? "underline" : ""}`}>
            {rule.from} → {rule.to}
          </span>
          {rule.language && (
            <span className="ms-1 text-ink-3">[{rule.language}]</span>
          )}
        </li>
      ))}
    </ul>
  );
};

const WordList: React.FC<{ words: string[] }> = ({ words }) => {
  const { t } = useTranslation();
  if (words.length === 0) {
    return (
      <span className="text-xs text-ink-3">
        {t("settings.debug.correctionLab.none")}
      </span>
    );
  }
  return <span className="text-xs font-mono">{words.join(", ")}</span>;
};

const PairResult: React.FC<{ pair: BenchPair }> = ({ pair }) => {
  const { t } = useTranslation();
  const lab = "settings.debug.correctionLab";
  return (
    <li
      className="border border-line rounded-md p-2 space-y-1"
      data-testid="bench-pair"
    >
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-mono text-sm">
          {pair.wrong || "∅"} → {pair.right || "∅"}
        </span>
        <StateChip state={pair.state} />
        {pair.verdict && (
          <span className="text-xs text-ink-2">
            {t(`${lab}.verdicts.${pair.verdict}`, pair.verdict)}
          </span>
        )}
        <span className="text-xs font-mono text-ink-3">
          {pair.state_reason}
        </span>
        <span
          className={`ms-auto text-xs ${SEES_TONE[pair.sees] ?? SEES_TONE.nothing}`}
          data-testid="bench-sees"
          data-sees={pair.sees}
        >
          {t(`${lab}.seesLabel`)}: {t(`${lab}.sees.${pair.sees}`, pair.sees)}
        </span>
      </div>
      <ol className="flex flex-wrap gap-x-3 gap-y-0.5 text-xs">
        {pair.gates.map((gate, index) => (
          <li
            key={`${gate.gate}-${index}`}
            title={gate.detail}
            className={gate.passed ? "text-ink-2" : "text-error"}
          >
            <span aria-hidden="true">{gate.passed ? "✓" : "✗"}</span>{" "}
            {t(`${lab}.gateNames.${gate.gate}`, gate.gate)}
            {gate.reason !== "ok" && (
              <span className="ms-1 font-mono text-ink-3">{gate.reason}</span>
            )}
          </li>
        ))}
      </ol>
      {pair.entry_id !== null && (
        <div className="text-xs text-ink-3">
          {t(`${lab}.seen`, { count: Number(pair.sightings) })}
          {pair.dictations.length > 0 && (
            <span className="ms-2">
              {t(`${lab}.dictations`, { list: pair.dictations.join(", ") })}
            </span>
          )}
        </div>
      )}
      {pair.word_added && pair.to && (
        <div className="text-xs text-moss">
          {t(`${lab}.wordAdded`, { word: pair.to })}
        </div>
      )}
      {pair.notice && <NoticePreview notice={pair.notice} />}
    </li>
  );
};

const ReportView: React.FC<{ report: BenchReport }> = ({ report }) => {
  const { t } = useTranslation();
  const lab = "settings.debug.correctionLab";
  const pairNotices = new Set(
    report.pairs.flatMap((p) => (p.notice ? [p.notice.entry_id] : [])),
  );
  const otherNotices = report.notices.filter(
    (n) => !pairNotices.has(n.entry_id),
  );
  return (
    <div className="space-y-2" data-testid="bench-report">
      {report.learning_off && (
        <p className="text-xs text-warning">{t(`${lab}.learningOff`)}</p>
      )}
      {report.capture && (
        <div className="text-xs space-y-1" data-testid="capture-replay">
          <ol className="flex flex-wrap gap-2">
            {report.capture.steps.map((step, index) => (
              <li key={index} className="font-mono" title={step.aligned ?? ""}>
                {index + 1}.{" "}
                {t(`${lab}.observations.${step.observation}`, step.observation)}
              </li>
            ))}
          </ol>
          <div className="text-ink-2">
            {t(
              `${lab}.captureOutcomes.${report.capture.outcome}`,
              report.capture.outcome,
            )}
            {report.capture.outcome === "learned" && (
              <span className="ms-1 font-mono text-ink-3">
                {t(
                  `${lab}.closeReasons.${report.capture.close}`,
                  report.capture.close,
                )}
              </span>
            )}
          </div>
        </div>
      )}
      {report.rules.length > 0 && (
        <ul
          className="flex flex-wrap gap-2 text-xs"
          data-testid="observation-rules"
        >
          {report.rules.map((rule) => (
            <li
              key={rule.rule}
              title={rule.detail}
              className={rule.fired ? "text-warning" : "text-ink-3"}
            >
              {t(`${lab}.gateNames.${rule.rule}`, rule.rule)}
              {rule.fired && (
                <span className="ms-1 font-mono">{rule.reason}</span>
              )}
            </li>
          ))}
        </ul>
      )}
      {report.pairs.length === 0 && !report.learning_off && (
        <p className="text-xs text-ink-3">{t(`${lab}.noRuns`)}</p>
      )}
      <ul className="space-y-2">
        {report.pairs.map((pair, index) => (
          <PairResult key={index} pair={pair} />
        ))}
      </ul>
      {report.reverted.map((r) => (
        <p key={`${r.output}-${r.heard}`} className="text-xs text-warning">
          {t(`${lab}.reverted`, { output: r.output, heard: r.heard })}
        </p>
      ))}
      {otherNotices.map((n) => (
        <NoticePreview key={n.entry_id} notice={n} />
      ))}
      <div className="grid grid-cols-2 gap-2 text-xs">
        {report.words_added.length > 0 && (
          <div>
            <Label>{t(`${lab}.wordsAdded`)}</Label>
            <WordList words={report.words_added} />
          </div>
        )}
        {report.words_removed.length > 0 && (
          <div>
            <Label>{t(`${lab}.wordsRemoved`)}</Label>
            <WordList words={report.words_removed} />
          </div>
        )}
        {report.rules_added.length > 0 && (
          <div>
            <Label>{t(`${lab}.rulesAdded`)}</Label>
            <RuleList rules={report.rules_added} />
          </div>
        )}
        {report.rules_removed.length > 0 && (
          <div>
            <Label>{t(`${lab}.rulesRemoved`)}</Label>
            <RuleList rules={report.rules_removed} />
          </div>
        )}
      </div>
    </div>
  );
};

export const CorrectionLab: React.FC = () => {
  const { t, i18n } = useTranslation();
  const lab = "settings.debug.correctionLab";
  const [original, setOriginal] = useState(PRESETS[0].original);
  const [corrected, setCorrected] = useState(PRESETS[0].corrected);
  const [source, setSource] = useState<Source>("history");
  const [language, setLanguage] = useState("");
  const [dictation, setDictation] = useState(1);
  const [newDictation, setNewDictation] = useState(false);
  const [report, setReport] = useState<BenchReport | null>(null);
  const [snapshot, setSnapshot] = useState<BenchSnapshot | null>(null);
  const [sentence, setSentence] = useState("");
  const [applied, setApplied] = useState<string | null>(null);
  const [snapshots, setSnapshots] = useState<string[]>([]);
  const [close, setClose] = useState<Close>("next_dictation");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const run = useCallback(async (work: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await work();
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setBusy(false);
    }
  }, []);

  const refresh = useCallback(async () => {
    setSnapshot(unwrap(await commands.benchState("lab")));
  }, []);

  useEffect(() => {
    void run(refresh);
  }, [run, refresh]);

  const nextDictationId = () => {
    const id = newDictation ? dictation + 1 : dictation;
    if (newDictation) {
      setDictation(id);
      setNewDictation(false);
    }
    return `lab-${id}`;
  };

  const observe = () =>
    run(async () => {
      const result = unwrap(
        await commands.benchObserve(
          "lab",
          original,
          corrected,
          source,
          nextDictationId(),
          language.trim() || null,
          // A capture is read as the anchor closes; History is always final.
          source === "capture" ? close : null,
        ),
      );
      setReport(result);
      await refresh();
    });

  const replay = () =>
    run(async () => {
      const result = unwrap(
        await commands.benchCapture(
          "lab",
          snapshots,
          close,
          original,
          nextDictationId(),
          language.trim() || null,
        ),
      );
      setReport(result);
      await refresh();
    });

  const act = (id: number, action: Action) =>
    run(async () => {
      setSnapshot(unwrap(await commands.benchAct("lab", id, action)));
    });

  const reset = (seed: boolean) =>
    run(async () => {
      setSnapshot(unwrap(await commands.benchReset("lab", seed)));
      setReport(null);
      setApplied(null);
      setDictation(1);
    });

  const apply = () =>
    run(async () => {
      setApplied(
        unwrap(
          await commands.benchApply("lab", sentence, language.trim() || null),
        ),
      );
    });

  const choosePreset = (preset: (typeof PRESETS)[number]) => {
    setOriginal(preset.original);
    setCorrected(preset.corrected);
    setLanguage(preset.language);
    setSnapshots([]);
  };

  return (
    <div className="px-4 py-3 space-y-4" data-testid="correction-lab">
      <p className="text-xs text-ink-3">{t(`${lab}.description`)}</p>

      <div className="space-y-1">
        <Label>{t(`${lab}.presets`)}</Label>
        <div className="flex flex-wrap gap-1">
          {PRESETS.map((preset) => (
            <Button
              key={preset.id}
              variant="secondary"
              size="sm"
              onClick={() => choosePreset(preset)}
            >
              {t(`${lab}.presetNames.${preset.id}`)}
            </Button>
          ))}
        </div>
      </div>

      <div className="grid grid-cols-2 gap-3">
        <div>
          <Label htmlFor="lab-original">{t(`${lab}.handyWrote`)}</Label>
          <Textarea
            id="lab-original"
            variant="compact"
            className="w-full"
            value={original}
            onChange={(e) => {
              const next = e.target.value;
              if (corrected === original) setCorrected(next);
              setOriginal(next);
            }}
          />
        </div>
        <div>
          <Label htmlFor="lab-corrected">{t(`${lab}.youCorrected`)}</Label>
          <Textarea
            id="lab-corrected"
            variant="compact"
            className="w-full"
            value={corrected}
            onChange={(e) => setCorrected(e.target.value)}
          />
        </div>
      </div>

      <div className="flex flex-wrap items-end gap-3">
        <div>
          <Label>{t(`${lab}.source`)}</Label>
          <Segmented
            name="lab-source"
            label={t(`${lab}.source`)}
            value={source}
            onChange={setSource}
            options={SOURCES.map((value) => ({
              value,
              label: t(`${lab}.sources.${value}`),
            }))}
          />
        </div>
        <div>
          <Label htmlFor="lab-language">{t(`${lab}.language`)}</Label>
          <Input
            id="lab-language"
            variant="compact"
            className="w-20"
            placeholder={t(`${lab}.languagePlaceholder`)}
            value={language}
            onChange={(e) => setLanguage(e.target.value)}
          />
        </div>
        <label
          className="flex items-center gap-1 text-xs text-ink-2"
          title={t(`${lab}.newDictationHint`)}
        >
          <input
            type="checkbox"
            checked={newDictation}
            onChange={(e) => setNewDictation(e.target.checked)}
          />
          {t(`${lab}.newDictation`)}
        </label>
        <span className="text-xs font-mono text-ink-3">
          {t(`${lab}.dictationId`, { id: `lab-${dictation}` })}
        </span>
        <Button size="sm" onClick={observe} disabled={busy}>
          {t(`${lab}.observe`)}
        </Button>
      </div>

      {error && (
        <p role="alert" className="text-xs text-error">
          {t(`${lab}.error`, { error })}
        </p>
      )}

      {report && (
        <section className="space-y-1">
          <Label>{t(`${lab}.result`)}</Label>
          <ReportView report={report} />
        </section>
      )}

      <section className="space-y-2" data-testid="bench-sandbox">
        <div className="flex items-center justify-between">
          <Label>{t(`${lab}.sandbox`)}</Label>
          <div className="flex gap-1">
            <Button
              variant="secondary"
              size="sm"
              onClick={() => reset(false)}
              disabled={busy}
            >
              {t(`${lab}.reset`)}
            </Button>
            <Button
              variant="secondary"
              size="sm"
              onClick={() => reset(true)}
              disabled={busy}
            >
              {t(`${lab}.resetFromSettings`)}
            </Button>
          </div>
        </div>
        {snapshot && snapshot.rows.length === 0 && (
          <p className="text-xs text-ink-3">{t(`${lab}.emptySandbox`)}</p>
        )}
        <ul className="space-y-1">
          {snapshot?.rows.map(({ entry, dictations, guard_language }) => (
            <li
              key={entry.id}
              className="flex flex-wrap items-center gap-2 text-xs"
              data-testid="bench-row"
            >
              <span className="font-mono text-sm">
                {entry.wrong} → {entry.right}
              </span>
              <StateChip state={entry.state} />
              <span className="text-ink-3">
                {t(`${lab}.sources.${entry.source}`, entry.source)}
              </span>
              <span className="text-ink-3">
                {t(`${lab}.seen`, { count: Number(entry.seen_count) })}
              </span>
              {dictations.length > 0 && (
                <span className="text-ink-3 font-mono">
                  {dictations.join(", ")}
                </span>
              )}
              <span className="ms-auto flex gap-1">
                {entry.state === "proposed" && (
                  <>
                    <Button
                      size="sm"
                      variant="secondary"
                      onClick={() => act(entry.id, "accept")}
                    >
                      {t(`${lab}.actions.accept`)}
                    </Button>
                    {guard_language && (
                      <Button
                        size="sm"
                        variant="secondary"
                        onClick={() => act(entry.id, "accept_in_language")}
                      >
                        {t(`${lab}.actions.acceptInLanguage`, {
                          language: languageName(guard_language, i18n.language),
                        })}
                      </Button>
                    )}
                    <Button
                      size="sm"
                      variant="danger-ghost"
                      onClick={() => act(entry.id, "reject")}
                    >
                      {t(`${lab}.actions.reject`)}
                    </Button>
                  </>
                )}
                {entry.state === "active" && (
                  <Button
                    size="sm"
                    variant="danger-ghost"
                    onClick={() => act(entry.id, "undo")}
                  >
                    {t(`${lab}.actions.undo`)}
                  </Button>
                )}
              </span>
            </li>
          ))}
        </ul>
        {snapshot && (
          <div className="grid grid-cols-2 gap-2">
            <div>
              <Label>{t(`${lab}.rules`)}</Label>
              <RuleList rules={snapshot.word_replacements} />
            </div>
            <div>
              <Label>{t(`${lab}.words`)}</Label>
              <WordList words={snapshot.custom_words} />
            </div>
          </div>
        )}
      </section>

      <section className="space-y-1">
        <Label htmlFor="lab-sentence">{t(`${lab}.trySentence`)}</Label>
        <div className="flex gap-2">
          <Input
            id="lab-sentence"
            variant="compact"
            className="flex-1"
            placeholder={t(`${lab}.trySentencePlaceholder`)}
            value={sentence}
            onChange={(e) => {
              setSentence(e.target.value);
              setApplied(null);
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") void apply();
            }}
          />
          <Button size="sm" variant="secondary" onClick={apply}>
            {t(`${lab}.apply`)}
          </Button>
        </div>
        {applied !== null && (
          <p className="text-sm" data-testid="bench-output">
            <span className="text-xs text-ink-3 me-2">
              {t(`${lab}.output`)}
            </span>
            {changedWords(sentence, applied).map((part, index) =>
              part.changed ? (
                <mark
                  key={index}
                  className="bg-moss-wash text-moss rounded px-0.5"
                >
                  {part.text}
                </mark>
              ) : (
                <React.Fragment key={index}>{part.text}</React.Fragment>
              ),
            )}
          </p>
        )}
      </section>

      <section className="space-y-2">
        <Label>{t(`${lab}.capture`)}</Label>
        <p className="text-xs text-ink-3">{t(`${lab}.captureHint`)}</p>
        <div className="flex flex-wrap items-center gap-2">
          <Button
            size="sm"
            variant="secondary"
            onClick={() => setSnapshots((list) => [...list, corrected])}
          >
            {t(`${lab}.addSnapshot`)}
          </Button>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => setSnapshots([])}
            disabled={snapshots.length === 0}
          >
            {t(`${lab}.clearSnapshots`)}
          </Button>
          <span className="text-xs text-ink-3">
            {t(`${lab}.snapshotCount`, { count: snapshots.length })}
          </span>
        </div>
        {snapshots.length > 0 && (
          <ol className="text-xs font-mono list-decimal ps-5 space-y-0.5">
            {snapshots.map((text, index) => (
              <li key={index}>{text}</li>
            ))}
          </ol>
        )}
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs text-ink-3">{t(`${lab}.closeReason`)}</span>
          <Segmented
            name="lab-close"
            label={t(`${lab}.closeReason`)}
            value={close}
            onChange={setClose}
            options={CLOSES.map((value) => ({
              value,
              label: t(`${lab}.closeReasons.${value}`),
            }))}
          />
          <Button size="sm" onClick={replay} disabled={busy}>
            {t(`${lab}.replay`)}
          </Button>
        </div>
      </section>
    </div>
  );
};
