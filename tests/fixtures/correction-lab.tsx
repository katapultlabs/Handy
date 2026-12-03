// Isolated UI fixture: the debug-mode Correction Lab card, with Tauri IPC
// mocked by a tiny fake sandbox. It never reaches the real learner.
import React from "react";
import { createRoot } from "react-dom/client";
import { mockIPC } from "@tauri-apps/api/mocks";
import type {
  BenchPair,
  BenchReport,
  BenchSnapshot,
  DictionaryRow,
} from "../../src/bindings";
import "../../src/App.css";

type Call = { command: string; payload: Record<string, unknown> | undefined };
const calls: Call[] = [];
Object.assign(window, { labCalls: calls });

let sandbox: BenchSnapshot = {
  rows: [],
  custom_words: [],
  word_replacements: [],
  spoken_languages: ["en"],
  learning_enabled: true,
};

const row = (state: string): DictionaryRow => ({
  id: 1,
  wrong: "catapult",
  right: "Katapult",
  source: "history",
  state,
  match_case: false,
  seen_count: 1,
  language: "en",
  created_at: 1,
  updated_at: 1,
});

const gates = (passed: boolean): BenchPair["gates"] => [
  { gate: "shape", passed: true, reason: "ok", detail: "1 to 3 words a side" },
  { gate: "charset", passed: true, reason: "ok", detail: "word characters" },
  ...(passed
    ? [
        { gate: "truncation", passed: true, reason: "ok", detail: "not cut" },
        { gate: "target", passed: true, reason: "name", detail: "name-like" },
        { gate: "heard", passed: true, reason: "real_word", detail: "a word" },
        { gate: "decision", passed: true, reason: "ok", detail: "" },
      ]
    : [
        {
          gate: "truncation",
          passed: false,
          reason: "cut_start",
          detail: "a read in mid-edit",
        },
      ]),
];

const report = (pair: BenchPair, source: string, id: string): BenchReport => ({
  learning_off: false,
  source,
  dictation_id: id,
  language: "en",
  pairs: [pair],
  reverted: [],
  notices: pair.notice ? [pair.notice] : [],
  words_added: pair.word_added && pair.to ? [pair.to] : [],
  words_removed: [],
  rules_added: pair.state === "active" ? sandbox.word_replacements : [],
  rules_removed: [],
  custom_words: sandbox.custom_words,
  word_replacements: sandbox.word_replacements,
  capture: null,
  rules: [],
});

const observe = (
  original: string,
  corrected: string,
  source: string,
  id: string,
): BenchReport => {
  if (corrected.startsWith("omething")) {
    return report(
      {
        wrong: "Something",
        right: "omething",
        gates: gates(false),
        from: null,
        to: null,
        verdict: null,
        decision: null,
        to_class: null,
        from_class: null,
        namey: false,
        match_case: false,
        state: "dropped",
        state_reason: "cut_start",
        entry_id: null,
        sightings: 0,
        dictations: [],
        word_added: false,
        notice: null,
        sees: "nothing",
      },
      source,
      id,
    );
  }
  // A first sighting the learner holds or offers: nothing pops up.
  const quiet = (
    wrong: string,
    right: string,
    state: string,
    decision: string,
    toClass: string,
    fromClass: string,
    reason: string,
    sees: string,
  ) =>
    report(
      {
        wrong,
        right,
        gates: gates(true),
        from: wrong,
        to: right,
        verdict: "act",
        decision,
        to_class: toClass,
        from_class: fromClass,
        namey: toClass === "name",
        match_case: false,
        state,
        state_reason: reason,
        entry_id: 2,
        sightings: 1,
        dictations: [id],
        word_added: false,
        notice: null,
        sees,
      },
      source,
      id,
    );
  if (corrected.includes("Kon") && source === "capture") {
    return quiet(
      "con",
      "Kon",
      "held_ask",
      "hold_ask",
      "name",
      "real_word",
      "asks_on_repeat",
      "nothing",
    );
  }
  if (corrected.includes("deployed") && source === "history") {
    return quiet(
      "deploy",
      "deployed",
      "offer",
      "offer",
      "plain",
      "real_word",
      "one_click_in_history",
      "offer",
    );
  }
  sandbox = {
    ...sandbox,
    rows: [{ entry: row("active"), dictations: [id], guard_language: null }],
    custom_words: ["Katapult"],
    word_replacements: [
      { from: "catapult", to: "Katapult", match_case: false },
    ],
  };
  return report(
    {
      wrong: "catapult",
      right: "Katapult",
      gates: gates(true),
      from: "catapult",
      to: "Katapult",
      verdict: "act",
      decision: "act",
      to_class: "name",
      from_class: "real_word",
      namey: true,
      match_case: false,
      state: "active",
      state_reason: "learned",
      entry_id: 1,
      sightings: 1,
      dictations: [id],
      word_added: true,
      notice: {
        kind: "learned",
        entry_id: 1,
        wrong: "catapult",
        right: "Katapult",
        guard_language: null,
      },
      sees: "pill",
    },
    source,
    id,
  );
};

mockIPC(
  (command, payload) => {
    const args = payload as Record<string, unknown>;
    calls.push({ command, payload: args });
    switch (command) {
      case "get_app_settings":
        return { app_language: "en" };
      case "bench_state":
        return structuredClone(sandbox);
      case "bench_reset":
        sandbox = {
          ...sandbox,
          rows: [],
          custom_words: [],
          word_replacements: [],
        };
        return structuredClone(sandbox);
      case "bench_observe":
        return observe(
          String(args.original),
          String(args.corrected),
          String(args.source),
          String(args.dictationId),
        );
      case "bench_capture": {
        const snapshots = args.snapshots as string[];
        const result = observe(
          String(args.pasted),
          snapshots[snapshots.length - 1] ?? String(args.pasted),
          "capture",
          String(args.dictationId),
        );
        return {
          ...result,
          capture: {
            steps: snapshots.map((text, index) => ({
              observation: "edited",
              aligned: text,
              at_ms: 950 * (index + 1),
            })),
            learned: snapshots[snapshots.length - 1] ?? null,
            outcome: "learned",
            close: "stable",
            close_at_ms: 950 * snapshots.length + 30000,
          },
          rules: [
            {
              rule: "final",
              fired: false,
              reason: "stable",
              detail: "closed by stable",
            },
            {
              rule: "in_progress",
              fired: true,
              reason: "in_progress",
              detail: "the caret stands on the word",
            },
          ],
        };
      }
      case "bench_act":
        sandbox = {
          ...sandbox,
          rows: [
            { entry: row("rejected"), dictations: [], guard_language: null },
          ],
          custom_words: [],
          word_replacements: [],
        };
        return structuredClone(sandbox);
      case "bench_apply":
        return String(args.text).replace(/\bcatapult\b/g, "Katapult");
    }
    return null;
  },
  { shouldMockEvents: true },
);

await import("../../src/i18n");
const { CorrectionLab } = await import(
  "../../src/components/settings/debug/CorrectionLab"
);
const { SettingsGroup } = await import("../../src/components/ui/SettingsGroup");
createRoot(document.getElementById("root")!).render(
  <main className="min-h-screen bg-background text-text p-8">
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <SettingsGroup title="Correction Lab">
        <CorrectionLab />
      </SettingsGroup>
    </div>
  </main>,
);
