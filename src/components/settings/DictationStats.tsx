import React, { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { listen } from "@tauri-apps/api/event";
import { commands, type DictationStats, type StatsWindow } from "@/bindings";
import { useSettings } from "@/hooks/useSettings";

type Span = "today" | "week";

const isEmpty = (w: StatsWindow) =>
  w.dictations === 0 && w.words_fixed === 0 && w.learned === 0;

/**
 * One quiet line of what Handy did for the person: dictations, words the
 * exact tier fixed, rules the learner turned on. Click to switch between
 * today and the last 7 days. Hidden while Experimental is off (nothing is
 * counted then) and while everything is zero.
 */
export const DictationStatsLine: React.FC<{ grouped?: boolean }> = ({
  grouped = false,
}) => {
  const { t } = useTranslation();
  const { getSetting } = useSettings();
  const experimental = getSetting("experimental_enabled") ?? false;
  const [stats, setStats] = useState<DictationStats | null>(null);
  const [span, setSpan] = useState<Span>("today");

  const load = useCallback(async () => {
    const result = await commands.getDictationStats();
    if (result.status === "ok") setStats(result.data);
  }, []);

  // Counted after each paste and each rule the learner turns on; a day can
  // also turn over while the window sits hidden.
  useEffect(() => {
    if (!experimental) return;
    void load();
    const stops = [
      listen("dictation-stats-changed", () => void load()),
      listen("dictionary-entries-changed", () => void load()),
    ];
    const onShow = () => {
      if (!document.hidden) void load();
    };
    document.addEventListener("visibilitychange", onShow);
    return () => {
      document.removeEventListener("visibilitychange", onShow);
      for (const stop of stops) void stop.then((fn) => fn());
    };
  }, [experimental, load]);

  if (!experimental || !stats || isEmpty(stats.week)) return null;

  // Nothing yet today: open on the week, so the line still says something.
  const shown: Span = isEmpty(stats.today) ? "week" : span;
  const w = stats[shown];
  const k = "settings.advanced.customWords.stats";
  const parts = [t(`${k}.dictations`, { count: w.dictations })];
  if (w.words_fixed > 0) parts.push(t(`${k}.fixed`, { count: w.words_fixed }));
  if (w.learned > 0) parts.push(t(`${k}.learned`, { count: w.learned }));
  const canSwitch = !isEmpty(stats.today);

  return (
    <div className={`px-4 pt-1 pb-2 ${grouped ? "" : "rounded-lg"}`}>
      <button
        type="button"
        data-testid="dictation-stats"
        className="text-xs text-ink-3 tabular-nums enabled:cursor-pointer enabled:hover:text-ink-2 rounded-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-logo-primary/40"
        disabled={!canSwitch}
        title={
          canSwitch
            ? t(shown === "today" ? `${k}.showWeek` : `${k}.showToday`)
            : undefined
        }
        onClick={() => setSpan(shown === "today" ? "week" : "today")}
      >
        {t(`${k}.line`, {
          span: t(`${k}.${shown}`),
          parts: parts.join(t(`${k}.separator`)),
        })}
      </button>
    </div>
  );
};
