// Isolated UI fixture: the Debug playground, with Tauri IPC mocked by a tiny
// fake practice copy. It never reaches the real learner or settings.
import React from "react";
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import { emit } from "@tauri-apps/api/event";
import type {
  AppSettings,
  BenchPair,
  BenchReport,
  BenchSnapshot,
  DictationTrace,
  TraceChange,
  WordReplacement,
} from "../../src/bindings";
import "../../src/App.css";

type Call = { command: string; payload: Record<string, unknown> | undefined };
const calls: Call[] = [];
Object.assign(window, {
  playgroundCalls: calls,
  sendDictation: (trace: DictationTrace) => emit("dictation-trace", trace),
});

const settings: Partial<AppSettings> = {
  app_language: "en",
  custom_words: ["Katapult", "Vercel"],
  word_replacements: [{ from: "catapult", to: "Katapult", match_case: false }],
  spoken_languages: ["en"],
  experimental_enabled: true,
};

const seed = (): BenchSnapshot => ({
  rows: [],
  custom_words: [...(settings.custom_words ?? [])],
  word_replacements: structuredClone(settings.word_replacements ?? []),
  spoken_languages: ["en"],
  learning_enabled: true,
});
let sandbox = seed();
let sightings = 0;

/** The practice copy's rules, applied with spans, like bench_apply_traced. */
const applyTraced = (heard: string) => {
  let text = heard;
  const changes: TraceChange[] = [];
  for (const rule of sandbox.word_replacements) {
    const at = text.toLowerCase().indexOf(rule.from.toLowerCase());
    if (at < 0) continue;
    text = text.slice(0, at) + rule.to + text.slice(at + rule.from.length);
    changes.push({
      start: at,
      end: at + rule.to.length,
      heard: heard.slice(at, at + rule.from.length),
      wrote: rule.to,
      why: sandbox.custom_words.includes(rule.to) ? "form" : "rule",
    });
  }
  // The sound tier, faked: a letter clump that sounds like a word.
  const clump = text.indexOf("VRCL");
  if (clump >= 0 && sandbox.custom_words.includes("Vercel")) {
    text = text.slice(0, clump) + "Vercel" + text.slice(clump + 4);
    changes.push({
      start: clump,
      end: clump + "Vercel".length,
      heard: "VRCL",
      wrote: "Vercel",
      why: "sound",
    });
  }
  return { text, changes };
};

const pair = (state: string, reason: string): BenchPair => ({
  wrong: "verselle",
  right: "Vercel",
  gates: [],
  from: "verselle",
  to: "Vercel",
  verdict: "act",
  decision: state === "active" ? "act" : "hold_ask",
  to_class: "known",
  from_class: "real_word",
  namey: true,
  match_case: false,
  state,
  state_reason: reason,
  entry_id: 7,
  sightings,
  dictations: [],
  word_added: false,
  notice:
    state === "active"
      ? {
          kind: "learned",
          entry_id: 7,
          wrong: "verselle",
          right: "Vercel",
          guard_language: null,
        }
      : null,
  sees: state === "active" ? "pill" : "nothing",
});

const report = (p: BenchPair, id: string): BenchReport => ({
  learning_off: false,
  source: "capture",
  dictation_id: id,
  language: "en",
  pairs: [p],
  reverted: [],
  notices: p.notice ? [p.notice] : [],
  words_added: [],
  words_removed: [],
  rules_added: [],
  rules_removed: [],
  custom_words: sandbox.custom_words,
  word_replacements: sandbox.word_replacements,
  capture: null,
});

mockIPC(
  (command, payload) => {
    calls.push({ command, payload: payload as Record<string, unknown> });
    const args = (payload ?? {}) as Record<string, unknown>;
    switch (command) {
      case "get_app_settings":
        return structuredClone(settings);
      case "bench_reset":
        sandbox = seed();
        sightings = 0;
        return structuredClone(sandbox);
      case "bench_state":
        return structuredClone(sandbox);
      case "bench_apply_traced":
        return applyTraced(String(args.heard));
      case "bench_observe": {
        const id = String(args.dictationId);
        // A real word fixed again: the learner asks, as the overlay would.
        if (String(args.corrected).includes("Kon")) {
          return report(
            {
              ...pair("ask", "needs_answer"),
              wrong: "con",
              right: "Kon",
              from: "con",
              to: "Kon",
              entry_id: 9,
              notice: {
                kind: "ask",
                entry_id: 9,
                wrong: "con",
                right: "Kon",
                guard_language: "en",
              },
              sees: "question",
            },
            id,
          );
        }
        if (!String(args.corrected).includes("Vercel")) {
          return report(
            { ...pair("dropped", "plain_target"), entry_id: null },
            id,
          );
        }
        sightings += 1;
        if (sightings < 2)
          return report(pair("held_ask", "asks_on_repeat"), id);
        const rule: WordReplacement = {
          from: "verselle",
          to: "Vercel",
          match_case: false,
        };
        sandbox.word_replacements = [...sandbox.word_replacements, rule];
        return report(pair("active", "learned"), id);
      }
      case "bench_act":
        sandbox.word_replacements = sandbox.word_replacements.filter(
          (rule) => rule.from !== "verselle",
        );
        return structuredClone(sandbox);
      case "bench_remove_word":
        sandbox.custom_words = sandbox.custom_words.filter(
          (word) => word !== args.word,
        );
        return structuredClone(sandbox);
      case "bench_keep": {
        const words = sandbox.custom_words.filter(
          (w) => !settings.custom_words!.includes(w),
        );
        const rules = sandbox.word_replacements.filter(
          (r) => !settings.word_replacements!.some((s) => s.from === r.from),
        );
        settings.custom_words = [...settings.custom_words!, ...words];
        settings.word_replacements = [...settings.word_replacements!, ...rules];
        return { words, rules };
      }
    }
    return null;
  },
  { shouldMockEvents: true },
);

const { useSettingsStore } = await import("../../src/stores/settingsStore");
useSettingsStore.setState({
  isLoading: false,
  settings: structuredClone(settings) as AppSettings,
});
await import("../../src/i18n");
const { Playground } = await import(
  "../../src/components/settings/debug/Playground"
);
const { SettingsGroup } = await import("../../src/components/ui/SettingsGroup");
const dark = new URLSearchParams(location.search).has("dark");
if (dark) document.documentElement.dataset.theme = "dark";
createRoot(document.getElementById("root")!).render(
  <main className="min-h-screen bg-background text-text p-8">
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <SettingsGroup title="Playground">
        <Playground />
      </SettingsGroup>
    </div>
  </main>,
);
