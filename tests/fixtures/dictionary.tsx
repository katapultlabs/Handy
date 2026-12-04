// Isolated UI fixture: the real Custom Words and Word Replacements settings,
// with Tauri IPC mocked. It never opens the user's database or settings.
import React from "react";
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import type {
  AppSettings,
  CustomWordEdit,
  DictationStats,
  DictionaryRow,
  WordReplacement,
  WordReplacementEdit,
} from "../../src/bindings";
import "../../src/App.css";

const params = new URLSearchParams(location.search);

const rows: DictionaryRow[] = [
  [1, "sense again", "sense", 1, null],
  [2, "catapult", "Katapult", 3, "en"],
  [3, "versal", "Vercel", 2, null],
].map(([id, wrong, right, seen, language]) => ({
  id: Number(id),
  wrong: String(wrong),
  right: String(right),
  source: "capture",
  state: "proposed",
  match_case: false,
  seen_count: Number(seen),
  language: language as string | null,
  created_at: 1,
  updated_at: 1,
}));

const settings: Partial<AppSettings> = {
  app_language: "en",
  custom_words: params.has("empty") ? [] : ["Vercel", "Claude Design"],
  word_replacements: params.has("empty")
    ? []
    : [
        { from: "Bersel", to: "vercel", match_case: false },
        { from: "Maine", to: "main", match_case: false },
      ],
  spoken_languages: params.has("languages") ? ["en", "es"] : ["en"],
  // `?stats` turns on Experimental, which shows the stats line.
  experimental_enabled: params.has("stats"),
};

const zero = { dictations: 0, words_fixed: 0, learned: 0 };
let stats: DictationStats = { today: { ...zero }, week: { ...zero } };
Object.assign(window, {
  /** Sets what get_dictation_stats returns and tells the window. */
  setStats: (next: DictationStats) => {
    stats = next;
    return emit("dictation-stats-changed", null);
  },
});

// The backend's one-item edits, as `dictionary_store::edit_*` applies them:
// a change the list no longer fits fails and changes nothing.
const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();
const sameRule = (a: WordReplacement, b: WordReplacement) =>
  same(a.from, b.from) &&
  same(a.to, b.to) &&
  (a.language ?? null) === (b.language ?? null);
const editWords = (edit: CustomWordEdit) => {
  const words = settings.custom_words!;
  const at = words.findIndex((word) => same(word, edit.word));
  if (edit.kind === "add") {
    if (at >= 0) throw "already a Custom Word";
    settings.custom_words = [...words, edit.word];
  } else {
    if (at < 0) throw "not a Custom Word";
    settings.custom_words = words.filter((_, i) => i !== at);
  }
  return structuredClone(settings.custom_words);
};
const editRules = (edit: WordReplacementEdit) => {
  const rules = settings.word_replacements!;
  const find = (rule: WordReplacement) =>
    rules.findIndex((r) => sameRule(r, rule));
  if (edit.kind === "add") {
    if (find(edit.rule) >= 0) throw "already a rule";
    settings.word_replacements = [...rules, edit.rule];
  } else if (edit.kind === "remove") {
    const at = find(edit.rule);
    if (at < 0) throw "no such rule";
    settings.word_replacements = rules.filter((_, i) => i !== at);
  } else {
    const at = find(edit.old);
    if (at < 0) throw "no such rule";
    settings.word_replacements = rules.map((r, i) => (i === at ? edit.new : r));
  }
  return structuredClone({
    word_replacements: settings.word_replacements,
    custom_words: settings.custom_words,
  });
};

type Call = { command: string; payload: Record<string, unknown> | undefined };
const calls: Call[] = [];
Object.assign(window, { dictionaryCalls: calls });
mockIPC(
  (command, payload) => {
    calls.push({ command, payload: payload as Record<string, unknown> });
    if (command === "get_app_settings") return structuredClone(settings);
    if (command === "get_dictation_stats") return structuredClone(stats);
    if (command === "list_dictionary_entries") {
      return structuredClone(rows.filter((row) => row.state === "proposed"));
    }
    if (command === "update_custom_words") {
      return editWords(payload?.edit as CustomWordEdit);
    }
    if (command === "update_word_replacements") {
      return editRules(payload?.edit as WordReplacementEdit);
    }
    if (
      command === "confirm_dictionary_entry" ||
      command === "reject_dictionary_entry"
    ) {
      const row = rows.find((row) => row.id === payload?.id)!;
      row.state =
        command === "confirm_dictionary_entry" ? "active" : "rejected";
      return structuredClone(row);
    }
  },
  { shouldMockEvents: true },
);

const { useSettingsStore } = await import("../../src/stores/settingsStore");
const { useNoticeStore } = await import("../../src/stores/noticeStore");
Object.assign(window, {
  /** The frontend's own notices, by title. */
  localNotices: () => useNoticeStore.getState().local.map((n) => n.title),
  /** A change made by another window or by the learner meanwhile. */
  editRulesElsewhere: editRules,
});
useSettingsStore.setState({
  isLoading: false,
  settings: structuredClone(settings) as AppSettings,
});
await import("../../src/i18n");
const { CustomWords } = await import(
  "../../src/components/settings/CustomWords"
);
const { WordReplacements } = await import(
  "../../src/components/settings/WordReplacements"
);
const { SettingsGroup } = await import("../../src/components/ui/SettingsGroup");
createRoot(document.getElementById("root")!).render(
  <main className="min-h-screen bg-background text-text p-8">
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <SettingsGroup title="Transcription">
        <CustomWords descriptionMode="tooltip" grouped />
        <WordReplacements descriptionMode="tooltip" grouped />
      </SettingsGroup>
    </div>
  </main>,
);
