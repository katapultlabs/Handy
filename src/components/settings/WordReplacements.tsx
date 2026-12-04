import React, { useId, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  ArrowRight,
  Check,
  Pencil,
  SlidersHorizontal,
  Trash2,
  X,
} from "lucide-react";
import type { WordReplacement, WordReplacementEdit } from "@/bindings";
import { notify } from "@/stores/noticeStore";
import { languageName } from "@/lib/constants/languages";
import {
  MAX_TERM_LENGTH,
  hasReplacementFor,
  languageKey,
  normalizeTerm,
  plainRules,
} from "@/lib/wordReplacements";
import { useSettings } from "../../hooks/useSettings";
import { isComposingKeyEvent } from "../../lib/utils/keyboard";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
import { Dropdown } from "../ui/Dropdown";
import { SettingContainer } from "../ui/SettingContainer";
import { Switch } from "../ui/Switch";

interface WordReplacementsProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

const ANY_LANGUAGE = "any";
// The usual "match case" glyph; a symbol, not copy, so it is not translated.
const MATCH_CASE_MARK = "Aa";

const iconButton =
  "grid place-items-center shrink-0 rounded-md p-1 text-ink-3 transition-colors cursor-pointer disabled:cursor-not-allowed disabled:opacity-50";

/**
 * Exact "when you hear this, write that" rules whose target is not one of
 * the Custom Words ("Maine → main"). A rule that writes a Custom Word shows
 * under that word's chip instead, as a "sounds like" form.
 */
export const WordReplacements: React.FC<WordReplacementsProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, editWordReplacements, isUpdating } = useSettings();
    const [from, setFrom] = useState("");
    const [to, setTo] = useState("");
    const toId = useId();
    const replacements = getSetting("word_replacements") || [];
    const customWords = getSetting("custom_words") || [];
    const spoken = getSetting("spoken_languages") ?? [];
    const updating = isUpdating("word_replacements");
    const rules = plainRules(replacements, customWords);
    const fromClean = normalizeTerm(from);
    const toClean = normalizeTerm(to);
    const canAdd =
      fromClean.length > 0 &&
      fromClean.length <= MAX_TERM_LENGTH &&
      toClean.length <= MAX_TERM_LENGTH &&
      !updating;

    // The language picker shows only for people who speak 2+ languages. It
    // also keeps a language a rule still uses after it left that list.
    const showLanguages = spoken.length >= 2;
    const languages = useMemo(() => {
      const codes = new Set(spoken.map(languageKey));
      for (const r of replacements) if (r.language) codes.add(r.language);
      return [...codes];
    }, [spoken, replacements]);

    const save = (edit: WordReplacementEdit) => editWordReplacements(edit);

    // A blank "Replace with" deletes the word. That needs the button, which
    // then reads "Remove word"; Enter never saves a deletion.
    const removes = toClean.length === 0;

    const handleAdd = async () => {
      if (!canAdd) return;
      if (hasReplacementFor(replacements, fromClean, null)) {
        notify({
          title: t("settings.advanced.wordReplacements.duplicate", {
            word: fromClean,
          }),
        });
        return;
      }
      const added = await save({
        kind: "add",
        rule: { from: fromClean, to: toClean, match_case: false },
      });
      if (added) {
        setFrom("");
        setTo("");
      }
    };

    const handleKey = (e: React.KeyboardEvent) => {
      if (isComposingKeyEvent(e.nativeEvent)) return;
      if (e.key === "Enter") {
        e.preventDefault();
        if (removes) document.getElementById(toId)?.focus();
        else void handleAdd();
      }
    };

    return (
      <>
        <SettingContainer
          title={t("settings.advanced.wordReplacements.title")}
          description={t("settings.advanced.wordReplacements.description")}
          descriptionMode={descriptionMode}
          grouped={grouped}
        >
          <div className="flex items-center gap-2">
            <Input
              type="text"
              className="w-28"
              value={from}
              onChange={(e) => setFrom(e.target.value)}
              onKeyDown={handleKey}
              placeholder={t(
                "settings.advanced.wordReplacements.fromPlaceholder",
              )}
              aria-label={t("settings.advanced.wordReplacements.fromLabel")}
              variant="compact"
              disabled={updating}
            />
            <ArrowRight
              className="size-3.5 shrink-0 text-ink-3"
              aria-hidden="true"
            />
            <Input
              id={toId}
              type="text"
              className="w-28"
              value={to}
              onChange={(e) => setTo(e.target.value)}
              onKeyDown={handleKey}
              placeholder={t(
                "settings.advanced.wordReplacements.toPlaceholder",
              )}
              aria-label={t("settings.advanced.wordReplacements.toLabel")}
              variant="compact"
              disabled={updating}
            />
            <Button
              onClick={() => void handleAdd()}
              disabled={!canAdd}
              variant="primary"
              size="md"
            >
              {removes
                ? t("settings.advanced.wordReplacements.addRemoval")
                : t("settings.advanced.wordReplacements.add")}
            </Button>
          </div>
        </SettingContainer>
        {rules.length > 0 && (
          <div
            className={`px-4 p-2 ${grouped ? "" : "rounded-lg border border-line"} divide-y divide-line`}
          >
            {rules.map(({ replacement, index }) => (
              <RuleRow
                key={`${replacement.from}-${replacement.language ?? ""}`}
                replacement={replacement}
                index={index}
                replacements={replacements}
                languages={languages}
                showLanguages={showLanguages}
                disabled={updating}
                onSave={save}
              />
            ))}
          </div>
        )}
      </>
    );
  },
);

interface RuleRowProps {
  replacement: WordReplacement;
  index: number;
  replacements: WordReplacement[];
  languages: string[];
  showLanguages: boolean;
  disabled: boolean;
  onSave: (edit: WordReplacementEdit) => Promise<boolean>;
}

const RuleRow: React.FC<RuleRowProps> = ({
  replacement,
  index,
  replacements,
  languages,
  showLanguages,
  disabled,
  onSave,
}) => {
  const { t, i18n } = useTranslation();
  const [editing, setEditing] = useState(false);
  const [optionsOpen, setOptionsOpen] = useState(false);
  const [draftFrom, setDraftFrom] = useState("");
  const [draftTo, setDraftTo] = useState("");
  const pair = { from: replacement.from, to: replacement.to };
  const optionsId = `word-replacement-options-${index}`;

  const replaceWith = (next: WordReplacement) =>
    onSave({ kind: "replace", old: replacement, new: next });

  const startEdit = () => {
    setDraftFrom(replacement.from);
    setDraftTo(replacement.to);
    setEditing(true);
  };

  // An edit keeps a rule's kind: a rule that writes a word cannot become a
  // deletion by a cleared field. Remove it and add a deletion instead.
  const draftValid = (nextFrom: string, nextTo: string) =>
    nextFrom.length > 0 && (nextTo.length > 0 || replacement.to === "");

  const saveEdit = async () => {
    const nextFrom = normalizeTerm(draftFrom);
    const nextTo = normalizeTerm(draftTo);
    if (
      !draftValid(nextFrom, nextTo) ||
      nextFrom.length > MAX_TERM_LENGTH ||
      nextTo.length > MAX_TERM_LENGTH
    ) {
      return;
    }
    if (
      hasReplacementFor(replacements, nextFrom, replacement.language, index)
    ) {
      notify({
        title: t("settings.advanced.wordReplacements.duplicate", {
          word: nextFrom,
        }),
      });
      return;
    }
    if (nextFrom === replacement.from && nextTo === replacement.to) {
      setEditing(false);
      return;
    }
    if (await replaceWith({ ...replacement, from: nextFrom, to: nextTo })) {
      setEditing(false);
    }
  };

  const onEditKey = (e: React.KeyboardEvent) => {
    if (isComposingKeyEvent(e.nativeEvent)) return;
    if (e.key === "Enter") {
      e.preventDefault();
      void saveEdit();
    } else if (e.key === "Escape") {
      e.preventDefault();
      setEditing(false);
    }
  };

  const setLanguage = (value: string) => {
    const language = value === ANY_LANGUAGE ? null : value;
    if (hasReplacementFor(replacements, replacement.from, language, index)) {
      notify({
        title: t("settings.advanced.wordReplacements.duplicate", {
          word: replacement.from,
        }),
      });
      return;
    }
    const next: WordReplacement = { ...replacement };
    if (language) next.language = language;
    else delete next.language;
    void replaceWith(next);
  };

  const removed = (
    <span className="italic font-normal text-ink-3">
      {t("settings.advanced.wordReplacements.emptyTarget")}
    </span>
  );

  return (
    <div className="py-1">
      <div className="flex min-h-8 items-center gap-1 text-sm">
        {editing ? (
          <>
            <Input
              type="text"
              className="w-28"
              value={draftFrom}
              onChange={(e) => setDraftFrom(e.target.value)}
              onKeyDown={onEditKey}
              aria-label={t("settings.advanced.wordReplacements.fromLabel")}
              variant="compact"
              disabled={disabled}
              autoFocus
            />
            <ArrowRight
              className="size-3.5 shrink-0 text-ink-3"
              aria-hidden="true"
            />
            <Input
              type="text"
              className="w-28"
              value={draftTo}
              onChange={(e) => setDraftTo(e.target.value)}
              onKeyDown={onEditKey}
              aria-label={t("settings.advanced.wordReplacements.toLabel")}
              variant="compact"
              disabled={disabled}
            />
            <span className="ms-auto flex items-center">
              <button
                type="button"
                onClick={() => void saveEdit()}
                disabled={
                  disabled ||
                  !draftValid(normalizeTerm(draftFrom), normalizeTerm(draftTo))
                }
                className={`${iconButton} hover:text-moss`}
                aria-label={t("settings.dictionary.save")}
                title={t("settings.dictionary.save")}
              >
                <Check className="size-4" aria-hidden="true" />
              </button>
              <button
                type="button"
                onClick={() => setEditing(false)}
                className={`${iconButton} hover:text-ink-2`}
                aria-label={t("settings.dictionary.cancel")}
                title={t("settings.dictionary.cancel")}
              >
                <X className="size-4" aria-hidden="true" />
              </button>
            </span>
          </>
        ) : (
          <>
            <button
              type="button"
              onClick={startEdit}
              disabled={disabled}
              className="group -ms-1.5 flex min-w-0 items-center gap-1.5 rounded-md px-1.5 py-0.5 text-start transition-colors cursor-pointer hover:bg-wash focus:outline-none focus-visible:bg-wash"
              aria-label={t("settings.advanced.wordReplacements.edit", pair)}
            >
              <span className="truncate text-ink-2">{replacement.from}</span>
              <ArrowRight
                className="size-3.5 shrink-0 text-ink-3"
                aria-hidden="true"
              />
              <span className="truncate font-semibold">
                {replacement.to || removed}
              </span>
              {/* The pencil slides in on hover: the row is editable. */}
              <Pencil
                className="size-3 shrink-0 -translate-x-1 text-ink-3 opacity-0 transition-all duration-150 group-hover:translate-x-0 group-hover:opacity-100 group-focus-visible:translate-x-0 group-focus-visible:opacity-100 motion-reduce:transition-none"
                aria-hidden="true"
              />
            </button>
            {replacement.match_case && (
              <span
                className="shrink-0 rounded-sm border border-line px-1 text-[10px] font-semibold text-ink-3"
                title={t("settings.advanced.wordReplacements.matchCase")}
              >
                {MATCH_CASE_MARK}
              </span>
            )}
            {replacement.language && (
              <span
                className="shrink-0 rounded-sm border border-line px-1 text-[10px] font-semibold uppercase text-ink-3"
                title={languageName(replacement.language, i18n.language)}
              >
                {replacement.language}
              </span>
            )}
            <span className="ms-auto flex items-center">
              <button
                type="button"
                onClick={() => setOptionsOpen((open) => !open)}
                aria-expanded={optionsOpen}
                aria-controls={optionsId}
                className={`${iconButton} ${optionsOpen ? "text-logo-primary" : ""} hover:text-logo-primary`}
                aria-label={t(
                  "settings.advanced.wordReplacements.options",
                  pair,
                )}
                title={t("settings.advanced.wordReplacements.options", pair)}
              >
                <SlidersHorizontal className="size-3.5" aria-hidden="true" />
              </button>
              <button
                type="button"
                onClick={() =>
                  void onSave({ kind: "remove", rule: replacement })
                }
                disabled={disabled}
                className={`${iconButton} hover:text-error`}
                aria-label={t(
                  "settings.advanced.wordReplacements.remove",
                  pair,
                )}
                title={t("settings.advanced.wordReplacements.remove", pair)}
              >
                <Trash2 className="size-3.5" aria-hidden="true" />
              </button>
            </span>
          </>
        )}
      </div>
      {optionsOpen && !editing && (
        <div
          id={optionsId}
          className="flex flex-wrap items-center gap-x-6 gap-y-2 pt-1 pb-1.5 text-xs text-ink-2 motion-safe:animate-drop"
        >
          <span className="flex items-center gap-2">
            <span id={`${optionsId}-case`}>
              {t("settings.advanced.wordReplacements.matchCase")}
            </span>
            <Switch
              checked={replacement.match_case ?? false}
              onChange={(match_case) =>
                void replaceWith({ ...replacement, match_case })
              }
              disabled={disabled}
              ariaLabelledBy={`${optionsId}-case`}
            />
          </span>
          {showLanguages && (
            <span className="flex items-center gap-2">
              <span>{t("settings.advanced.wordReplacements.language")}</span>
              <Dropdown
                className="min-w-36"
                selectedValue={replacement.language ?? ANY_LANGUAGE}
                onSelect={setLanguage}
                disabled={disabled}
                options={[
                  {
                    value: ANY_LANGUAGE,
                    label: t("settings.dictionary.anyLanguage"),
                  },
                  ...languages.map((code) => ({
                    value: code,
                    label: languageName(code, i18n.language),
                  })),
                ]}
              />
            </span>
          )}
        </div>
      )}
    </div>
  );
};
