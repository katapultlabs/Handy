import { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { commands, type DictionaryRow } from "@/bindings";

/**
 * Accepts corrections. The backend writes each rule into
 * `word_replacements` (and the target into `custom_words` when it reads like
 * a name), then emits the change event that makes the window reload
 * settings. Confirming a pair twice changes nothing.
 */
export const applyCorrections = async (rows: DictionaryRow[]) => {
  for (const { id } of rows) {
    const result = await commands.confirmDictionaryEntry(id);
    if (result.status !== "ok") throw new Error(result.error);
  }
};

type Outcome = { status: "ok" } | { status: "error"; error: string };

/**
 * Corrections the learner proposed and the user has not answered yet, most
 * often seen first. Accept makes the rule active; dismiss marks the pair
 * rejected so it is never proposed again.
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
