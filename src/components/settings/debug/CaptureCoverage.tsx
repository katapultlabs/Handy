import React, { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { commands, type DayCounter } from "@/bindings";

// Debug-only: macOS capture outcomes per application over the last 30 days,
// from the `name@bundle.id` counters (src-tauri/src/dictionary_capture.rs).
// Only bundle identifiers and counts: no text.

/** Outcomes in pipeline order; others follow by name. */
const ORDER = [
  "paste",
  "anchor",
  "skip_no_element",
  "skip_no_range",
  "skip_secure",
  "skip_late",
  "unaligned",
  "aligned_reformatted",
  "judged_on_clear",
];
const TOP_APPS = 6;

type AppRow = { app: string; outcomes: [string, number][]; pastes: number };

const byApp = (counters: DayCounter[]): AppRow[] => {
  const apps = new Map<string, Map<string, number>>();
  for (const { name, n } of counters) {
    const at = name.lastIndexOf("@");
    if (at <= 0) continue;
    const outcome = name.slice(0, at);
    const app = name.slice(at + 1);
    const row = apps.get(app) ?? new Map<string, number>();
    row.set(outcome, (row.get(outcome) ?? 0) + n);
    apps.set(app, row);
  }
  const rank = (name: string) => {
    const index = ORDER.indexOf(name);
    return index === -1 ? ORDER.length : index;
  };
  return [...apps.entries()]
    .map(([app, row]) => ({
      app,
      pastes: row.get("paste") ?? 0,
      outcomes: [...row.entries()].sort(
        ([a], [b]) => rank(a) - rank(b) || a.localeCompare(b),
      ),
    }))
    .sort((a, b) => b.pastes - a.pastes || a.app.localeCompare(b.app))
    .slice(0, TOP_APPS);
};

export const CaptureCoverage: React.FC = () => {
  const { t } = useTranslation();
  const [rows, setRows] = useState<AppRow[] | null>(null);

  useEffect(() => {
    let live = true;
    commands
      .getDictionaryUsage()
      .then((result) => {
        if (live && result.status === "ok")
          setRows(byApp(result.data.counters));
      })
      .catch(() => {
        // No store (a browser preview): show nothing.
      });
    return () => {
      live = false;
    };
  }, []);

  if (rows === null) return null;
  return (
    <div className="pt-3 space-y-1">
      <div className="text-xs font-medium text-ink-2">
        {t("settings.debug.correctionLab.captureByApp")}
      </div>
      {rows.length === 0 ? (
        <span className="text-xs text-ink-3">
          {t("settings.debug.correctionLab.captureByAppNone")}
        </span>
      ) : (
        <ul className="text-xs font-mono space-y-0.5">
          {rows.map((row) => (
            <li key={row.app}>
              <span className="text-text">{row.app}</span>
              <span className="ms-2 text-ink-3">
                {row.outcomes.map(([name, n]) => `${name} ${n}`).join(" · ")}
              </span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
};
