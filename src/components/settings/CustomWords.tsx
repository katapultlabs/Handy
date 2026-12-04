import React, { useState } from "react";
import { useTranslation } from "react-i18next";
import { ArrowRight, Check, ChevronDown, Plus, X } from "lucide-react";
import type { DictionaryRow, WordReplacement } from "@/bindings";
import { notify } from "@/stores/noticeStore";
import { useSuggestions } from "@/hooks/useSuggestions";
import { languageName } from "@/lib/constants/languages";
import {
  MAX_TERM_LENGTH,
  formsOf,
  hasReplacementFor,
  normalizeTerm,
  sameTerm,
} from "@/lib/wordReplacements";
import { useSettings } from "../../hooks/useSettings";
import { isComposingKeyEvent } from "../../lib/utils/keyboard";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
import { SettingContainer } from "../ui/SettingContainer";
import { DictationStatsLine } from "./DictationStats";

interface CustomWordsProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

const iconButton =
  "grid place-items-center rounded-md p-1 text-ink-3 transition-colors cursor-pointer disabled:cursor-not-allowed disabled:opacity-50";

/**
 * Custom Words, one chip per word. A chip with "sounds like" forms (the
 * word replacements that write that word) shows how many it has; clicking
 * the chip opens them in place. Corrections the learner proposed sit above
 * the chips as dashed chips with accept and dismiss.
 */
export const CustomWords: React.FC<CustomWordsProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, editCustomWords, isUpdating } = useSettings();
    const [newWord, setNewWord] = useState("");
    const [openWord, setOpenWord] = useState<string | null>(null);
    const customWords = getSetting("custom_words") || [];
    const replacements = getSetting("word_replacements") || [];
    const normalizedWord = normalizeTerm(newWord);
    const updatingWords = isUpdating("custom_words");

    const handleAddWord = async () => {
      if (!normalizedWord || normalizedWord.length > MAX_TERM_LENGTH) return;
      if (customWords.some((word) => sameTerm(word, normalizedWord))) {
        notify({
          title: t("settings.advanced.customWords.duplicate", {
            word: normalizedWord,
          }),
        });
        return;
      }
      if (await editCustomWords({ kind: "add", word: normalizedWord })) {
        setNewWord("");
      }
    };

    // The word's forms stay as plain rules below, so nothing applies
    // silently and nothing is lost by a stray click.
    const handleRemoveWord = (wordToRemove: string) => {
      if (openWord === wordToRemove) setOpenWord(null);
      void editCustomWords({ kind: "remove", word: wordToRemove });
    };

    const handleKeyPress = (e: React.KeyboardEvent) => {
      if (isComposingKeyEvent(e.nativeEvent)) return;
      if (e.key === "Enter") {
        e.preventDefault();
        void handleAddWord();
      }
    };

    return (
      <>
        <SettingContainer
          title={t("settings.advanced.customWords.title")}
          description={t("settings.advanced.customWords.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        >
          <div className="flex items-center gap-2">
            <Input
              type="text"
              className="max-w-40"
              value={newWord}
              onChange={(e) => setNewWord(e.target.value)}
              onKeyDown={handleKeyPress}
              placeholder={t("settings.advanced.customWords.placeholder")}
              variant="compact"
              disabled={updatingWords}
            />
            <Button
              onClick={() => void handleAddWord()}
              disabled={
                !normalizedWord ||
                normalizedWord.length > MAX_TERM_LENGTH ||
                updatingWords
              }
              variant="primary"
              size="md"
            >
              {t("settings.advanced.customWords.add")}
            </Button>
          </div>
        </SettingContainer>
        <DictationStatsLine grouped={grouped} />
        <Suggestions grouped={grouped} />
        {customWords.length > 0 && (
          <div
            className={`px-4 p-2 ${grouped ? "" : "rounded-lg border border-line"} flex flex-wrap items-start gap-1.5`}
          >
            {customWords.map((word) => (
              <WordChip
                key={word}
                word={word}
                replacements={replacements}
                open={openWord === word}
                onToggle={() =>
                  setOpenWord((current) => (current === word ? null : word))
                }
                onRemove={() => handleRemoveWord(word)}
                disabled={updatingWords}
              />
            ))}
          </div>
        )}
      </>
    );
  },
);

interface WordChipProps {
  word: string;
  replacements: WordReplacement[];
  open: boolean;
  onToggle: () => void;
  onRemove: () => void;
  disabled: boolean;
}

/**
 * Closed: the word, a count of its forms, and a remove button. Open: the
 * chip widens to the full row, in place, and lists its forms with a field
 * to add one.
 */
const WordChip: React.FC<WordChipProps> = ({
  word,
  replacements,
  open,
  onToggle,
  onRemove,
  disabled,
}) => {
  const { t } = useTranslation();
  const { editWordReplacements, isUpdating } = useSettings();
  const [newForm, setNewForm] = useState("");
  const forms = formsOf(word, replacements);
  const panelId = `custom-word-forms-${word.replace(/\W+/g, "-")}`;
  const updating = isUpdating("word_replacements");
  const normalizedForm = normalizeTerm(newForm);

  const addForm = async () => {
    if (!normalizedForm || normalizedForm.length > MAX_TERM_LENGTH) return;
    if (sameTerm(normalizedForm, word)) {
      setNewForm("");
      return;
    }
    if (hasReplacementFor(replacements, normalizedForm, null)) {
      notify({
        title: t("settings.advanced.customWords.formDuplicate", {
          form: normalizedForm,
        }),
      });
      return;
    }
    const added = await editWordReplacements({
      kind: "add",
      rule: { from: normalizedForm, to: word, match_case: false },
    });
    if (added) setNewForm("");
  };

  const removeForm = (rule: WordReplacement) =>
    void editWordReplacements({ kind: "remove", rule });

  const onFormKey = (e: React.KeyboardEvent) => {
    if (isComposingKeyEvent(e.nativeEvent)) return;
    if (e.key === "Enter") {
      e.preventDefault();
      void addForm();
    } else if (e.key === "Escape") {
      e.preventDefault();
      onToggle();
    }
  };

  const removeWordButton = (
    <button
      type="button"
      onClick={onRemove}
      disabled={disabled}
      className={`${iconButton} hover:text-error`}
      aria-label={t("settings.advanced.customWords.remove", { word })}
      title={t("settings.advanced.customWords.remove", { word })}
    >
      <X className="size-3" aria-hidden="true" />
    </button>
  );

  if (!open) {
    return (
      <span className="group inline-flex items-center rounded-lg border border-line bg-wash text-xs font-medium transition-colors hover:border-logo-primary focus-within:border-logo-primary">
        <button
          type="button"
          onClick={onToggle}
          aria-expanded={false}
          aria-label={t("settings.advanced.customWords.formsFor", { word })}
          className="inline-flex items-center gap-1.5 ps-2 py-1 cursor-pointer focus:outline-none"
        >
          <span>{word}</span>
          {forms.length > 0 && (
            <span
              // Remounts on change, so a new form pops the count in.
              key={forms.length}
              className="min-w-4 rounded-full bg-line px-1 text-center text-[10px] leading-4 tabular-nums text-ink-2 motion-safe:animate-rise"
              title={t("settings.advanced.customWords.formsCount", {
                count: forms.length,
              })}
            >
              {forms.length}
            </span>
          )}
          {/* The chevron slides in on hover: the chip opens. */}
          <ChevronDown
            className="size-3 -ms-1 w-0 opacity-0 transition-all duration-150 group-hover:ms-0 group-hover:w-3 group-hover:opacity-60 group-focus-within:ms-0 group-focus-within:w-3 group-focus-within:opacity-60 motion-reduce:transition-none"
            aria-hidden="true"
          />
        </button>
        <span className="pe-0.5">{removeWordButton}</span>
      </span>
    );
  }

  return (
    <div
      id={panelId}
      className="basis-full rounded-lg border border-logo-primary/60 bg-logo-primary/5 motion-safe:animate-drop"
    >
      <div className="flex items-center gap-2 ps-2 pe-1 pt-1">
        <button
          type="button"
          onClick={onToggle}
          aria-expanded={true}
          aria-controls={panelId}
          aria-label={t("settings.advanced.customWords.formsFor", { word })}
          className="inline-flex items-center gap-1.5 py-0.5 text-sm font-semibold cursor-pointer focus:outline-none focus-visible:underline"
        >
          <ChevronDown
            className="size-3.5 rotate-180 text-ink-3 transition-transform motion-reduce:transition-none"
            aria-hidden="true"
          />
          {word}
        </button>
        <span className="ms-auto">{removeWordButton}</span>
      </div>
      <div className="flex flex-wrap items-center gap-1.5 px-2 pt-1 pb-2">
        <span className="text-xs text-ink-3">
          {t("settings.advanced.customWords.soundsLike")}
        </span>
        {forms.map(({ replacement }) => (
          <span
            key={`${replacement.from}-${replacement.language ?? ""}`}
            className="inline-flex items-center rounded-md border border-line bg-background ps-1.5 text-xs motion-safe:animate-rise"
          >
            {replacement.from}
            {replacement.language && (
              <span className="ms-1 text-[10px] uppercase text-ink-3">
                {replacement.language}
              </span>
            )}
            <button
              type="button"
              onClick={() => removeForm(replacement)}
              disabled={updating}
              className={`${iconButton} hover:text-error`}
              aria-label={t("settings.advanced.customWords.removeForm", {
                form: replacement.from,
              })}
              title={t("settings.advanced.customWords.removeForm", {
                form: replacement.from,
              })}
            >
              <X className="size-3" aria-hidden="true" />
            </button>
          </span>
        ))}
        <Input
          type="text"
          className="w-36 text-xs"
          value={newForm}
          onChange={(e) => setNewForm(e.target.value)}
          onKeyDown={onFormKey}
          placeholder={t("settings.advanced.customWords.formPlaceholder")}
          aria-label={t("settings.advanced.customWords.formLabel", { word })}
          variant="compact"
          disabled={updating}
          autoFocus
        />
        {normalizedForm && (
          <button
            type="button"
            onClick={() => void addForm()}
            disabled={updating || normalizedForm.length > MAX_TERM_LENGTH}
            className={`${iconButton} hover:text-logo-primary motion-safe:animate-fade`}
            aria-label={t("settings.advanced.customWords.addForm", {
              form: normalizedForm,
              word,
            })}
            title={t("settings.advanced.customWords.addForm", {
              form: normalizedForm,
              word,
            })}
          >
            <Plus className="size-3.5" aria-hidden="true" />
          </button>
        )}
      </div>
    </div>
  );
};

/**
 * Corrections the learner proposed, as dashed chips: misheard, arrow,
 * correct, then accept and dismiss. Accepting writes the rule into
 * settings, so it shows up as a form under its word or as a plain rule.
 */
const Suggestions: React.FC<{ grouped: boolean }> = ({ grouped }) => {
  const { t, i18n } = useTranslation();
  const { getSetting } = useSettings();
  const { suggestions, accept, dismiss } = useSuggestions();
  const [busyId, setBusyId] = useState<number | null>(null);
  const showLanguage = (getSetting("spoken_languages") ?? []).length >= 2;

  if (suggestions.length === 0) return null;

  const run = async (
    row: DictionaryRow,
    action: (row: DictionaryRow) => Promise<{ status: "ok" | "error" }>,
  ) => {
    setBusyId(row.id);
    const result = await action(row);
    setBusyId(null);
    if (result.status === "error") {
      notify({ title: t("settings.dictionary.actionError") });
    }
  };

  return (
    <div
      className={`px-4 p-2 ${grouped ? "" : "rounded-lg border border-line"} flex flex-wrap items-center gap-1.5`}
      role="group"
      aria-label={t("settings.advanced.customWords.suggestions")}
    >
      <span className="me-0.5 text-xs text-ink-3">
        {t("settings.advanced.customWords.suggestions")}
      </span>
      {suggestions.map((row) => {
        const busy = busyId === row.id;
        const pair = { wrong: row.wrong, right: row.right };
        return (
          <span
            key={row.id}
            className="inline-flex items-center gap-1 rounded-lg border border-dashed border-plum-pick bg-background ps-2 text-xs motion-safe:animate-rise"
            title={
              row.seen_count > 1
                ? t("settings.advanced.customWords.seen", {
                    count: row.seen_count,
                  })
                : undefined
            }
          >
            <span className="text-ink-3">{row.wrong}</span>
            <ArrowRight className="size-3 text-ink-3" aria-hidden="true" />
            <span className="font-semibold">{row.right}</span>
            {showLanguage && row.language && (
              <span
                className="text-[10px] uppercase text-ink-3"
                title={languageName(row.language, i18n.language)}
              >
                {row.language}
              </span>
            )}
            <span className="flex items-center ps-0.5 pe-0.5">
              <button
                type="button"
                onClick={() => run(row, accept)}
                disabled={busy}
                className={`${iconButton} hover:text-moss`}
                aria-label={t("settings.advanced.customWords.accept", pair)}
                title={t("settings.advanced.customWords.accept", pair)}
              >
                <Check className="size-3.5" aria-hidden="true" />
              </button>
              <button
                type="button"
                onClick={() => run(row, dismiss)}
                disabled={busy}
                className={`${iconButton} hover:text-error`}
                aria-label={t("settings.advanced.customWords.dismiss", pair)}
                title={t("settings.advanced.customWords.dismiss", pair)}
              >
                <X className="size-3.5" aria-hidden="true" />
              </button>
            </span>
          </span>
        );
      })}
    </div>
  );
};
