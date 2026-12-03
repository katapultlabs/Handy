import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { commands, type DictionaryRow, type WordReplacement } from "@/bindings";
import { useSettingsStore } from "@/stores/settingsStore";
import {
  hasReplacementFor,
  looksLikeName,
  sameTerm,
} from "@/lib/wordReplacements";

/**
 * Writes accepted corrections into the settings that apply them:
 * `word_replacements` always, and `custom_words` when the target reads like
 * a name. Settings are written before the learner is told, because the
 * learner's change event makes the window reload settings.
 */
export const applyCorrections = async (rows: DictionaryRow[]) => {
  const { getSetting, updateSetting } = useSettingsStore.getState();
  const replacements = [...(getSetting("word_replacements") ?? [])];
  const words = [...(getSetting("custom_words") ?? [])];
  let replacementsChanged = false;
  let wordsChanged = false;

  for (const row of rows) {
    if (sameTerm(row.wrong, row.right)) continue;
    // Rules apply in every language unless the user scopes one: a learned
    // tag mis-scoped names that should cross languages.
    if (!hasReplacementFor(replacements, row.wrong, null)) {
      const next: WordReplacement = {
        from: row.wrong,
        to: row.right,
        match_case: false,
      };
      replacements.push(next);
      replacementsChanged = true;
    }
    if (
      looksLikeName(row.right) &&
      !words.some((word) => sameTerm(word, row.right))
    ) {
      words.push(row.right);
      wordsChanged = true;
    }
  }

  // Words first, so the new replacements land under their chip at once.
  // updateSetting reverts the store when the backend refuses a value.
  if (wordsChanged) {
    await updateSetting("custom_words", words);
    const saved = useSettingsStore.getState().getSetting("custom_words");
    if (JSON.stringify(saved) !== JSON.stringify(words)) {
      throw new Error("custom_words was not saved");
    }
  }
  if (replacementsChanged) {
    await updateSetting("word_replacements", replacements);
    const saved = useSettingsStore.getState().getSetting("word_replacements");
    if (JSON.stringify(saved) !== JSON.stringify(replacements)) {
      throw new Error("word_replacements was not saved");
    }
  }
};

type Outcome = { status: "ok" } | { status: "error"; error: string };

/**
 * Corrections the learner proposed and the user has not answered yet, most
 * often seen first. Accept writes the rule into settings and marks the pair
 * confirmed; dismiss marks it rejected so it is never proposed again.
 */
export const useSuggestions = () => {
  const [suggestions, setSuggestions] = useState<DictionaryRow[]>([]);

  const reload = useCallback(async () => {
    const result = await commands.listDictionaryEntries();
    if (result.status !== "ok") return;
    setSuggestions(
      result.data
        .filter((row) => row.state === "proposed")
        .sort(
          (a, b) => b.seen_count - a.seen_count || b.updated_at - a.updated_at,
        ),
    );
  }, []);

  useEffect(() => {
    void reload();
    const unlisten = listen("dictionary-entries-changed", () => void reload());
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [reload]);

  const accept = useCallback(async (row: DictionaryRow): Promise<Outcome> => {
    try {
      await applyCorrections([row]);
      const result = await commands.confirmDictionaryEntry(row.id);
      if (result.status === "error") return result;
      setSuggestions((rows) => rows.filter((r) => r.id !== row.id));
      return { status: "ok" };
    } catch (error) {
      return { status: "error", error: String(error) };
    }
  }, []);

  const dismiss = useCallback(async (row: DictionaryRow): Promise<Outcome> => {
    try {
      const result = await commands.rejectDictionaryEntry(row.id);
      if (result.status === "error") return result;
      setSuggestions((rows) => rows.filter((r) => r.id !== row.id));
      return { status: "ok" };
    } catch (error) {
      return { status: "error", error: String(error) };
    }
  }, []);

  return { suggestions, accept, dismiss };
};
