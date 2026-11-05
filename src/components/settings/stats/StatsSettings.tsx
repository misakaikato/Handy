import React, { useCallback, useEffect, useState } from "react";
import { save } from "@tauri-apps/plugin-dialog";
import { useTranslation } from "react-i18next";
import { notify } from "@/stores/noticeStore";
import {
  commands,
  events,
  type Badge,
  type DailyStat,
  type LearnedWordEvent,
  type StatsSummary,
} from "@/bindings";
import { Button } from "../../ui/Button";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { DailyChart } from "./DailyChart";
import { ActivityHeatmap } from "./ActivityHeatmap";
import { Badges } from "./Badges";
import { SpeechHabits } from "./SpeechHabits";
import { StatCard } from "./StatCard";

const RANGES = [1, 7, 30] as const;
type RangeDays = (typeof RANGES)[number];

const LEARNED_WORDS_LIMIT = 10;

type Summaries = Partial<Record<RangeDays, StatsSummary | null>>;

const rangeLabelKey: Record<RangeDays, string> = {
  1: "settings.stats.periods.today",
  7: "settings.stats.periods.week",
  30: "settings.stats.periods.month",
};

const numberFormatter = (locale: string) =>
  new Intl.NumberFormat(locale, { maximumFractionDigits: 0 });

const ms = (value: number, locale: string) =>
  `${numberFormatter(locale).format(Math.round(value))}ms`;

/** Rounds down, so an estimate never claims time it can't account for. */
const duration = (milliseconds: number, locale: string) => {
  const inUnit = (value: number, unit: "second" | "minute" | "hour") =>
    new Intl.NumberFormat(locale, {
      style: "unit",
      unit,
      unitDisplay: "short",
      maximumFractionDigits: 0,
    }).format(value);
  const seconds = Math.floor(milliseconds / 1000);
  if (seconds < 60) return inUnit(seconds, "second");
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return inUnit(minutes, "minute");
  const hours = inUnit(Math.floor(minutes / 60), "hour");
  return minutes % 60 === 0
    ? hours
    : `${hours} ${inUnit(minutes % 60, "minute")}`;
};

export const StatsSettings: React.FC = () => {
  const { t, i18n } = useTranslation();
  const [range, setRange] = useState<RangeDays>(7);
  const [summaries, setSummaries] = useState<Summaries>({});
  const [yearDaily, setYearDaily] = useState<DailyStat[] | null>(null);
  const [learnedWords, setLearnedWords] = useState<LearnedWordEvent[] | null>(
    null,
  );
  const [badges, setBadges] = useState<Badge[] | null>(null);
  const [loadError, setLoadError] = useState(false);

  const fmt = numberFormatter(i18n.language);

  const load = useCallback(async () => {
    setLoadError(false);
    try {
      const [today, week, month, year, learned, earned] = await Promise.all([
        commands.getDictationStats(1),
        commands.getDictationStats(7),
        commands.getDictationStats(30),
        commands.getDictationStats(365),
        commands.getRecentLearnedWords(LEARNED_WORDS_LIMIT),
        commands.getBadges(),
      ]);
      if (
        today.status !== "ok" ||
        week.status !== "ok" ||
        month.status !== "ok" ||
        year.status !== "ok" ||
        learned.status !== "ok" ||
        earned.status !== "ok"
      ) {
        throw new Error("stats command failed");
      }
      setSummaries({
        1: today.data,
        7: week.data,
        30: month.data,
      });
      setYearDaily(year.data.daily);
      setLearnedWords(learned.data);
      setBadges(earned.data);
    } catch (error) {
      console.error("Failed to load stats:", error);
      setLoadError(true);
    }
  }, []);

  useEffect(() => {
    load();
  }, [load]);

  // A new dictation (or a learned-word correction) invalidates everything.
  useEffect(() => {
    const unlisten = events.historyUpdatePayload.listen(() => {
      load();
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [load]);

  const summary = summaries[range];

  const handleExport = async () => {
    let path: string | null = null;
    try {
      path = await save({
        title: t("settings.stats.export"),
        defaultPath: "handy-stats.csv",
        filters: [{ name: "CSV", extensions: ["csv"] }],
      });
    } catch (error) {
      console.error("Save dialog failed:", error);
    }
    if (!path) return;
    const result = await commands.exportStatsCsv(path);
    if (result.status === "ok") {
      notify({
        title: t("settings.stats.exportSuccess", { count: result.data }),
        level: "info",
      });
    } else {
      notify({ title: t("settings.stats.exportError") });
    }
  };

  return (
    <div className="max-w-3xl w-full mx-auto space-y-6">
      <div className="flex items-center justify-between px-4">
        <h2 className="text-xs font-medium text-ink-3 uppercase tracking-wide">
          {t("settings.stats.title")}
        </h2>
        <Button variant="secondary" size="sm" onClick={handleExport}>
          {t("settings.stats.export")}
        </Button>
      </div>

      <div className="flex gap-1 px-4">
        {RANGES.map((r) => (
          <Button
            key={r}
            variant={r === range ? "primary-soft" : "secondary"}
            size="sm"
            onClick={() => setRange(r)}
          >
            {t(rangeLabelKey[r])}
          </Button>
        ))}
      </div>

      {loadError && (
        <div className="px-4 py-3 text-sm text-warning">
          {t("settings.stats.loadError")}
        </div>
      )}

      {summary && (
        <>
          <div className="bg-background border border-line rounded-lg flex flex-wrap divide-x divide-line">
            <StatCard
              label={t("settings.stats.dictations")}
              value={fmt.format(summary.dictations)}
            />
            <StatCard
              label={t("settings.stats.characters")}
              value={fmt.format(summary.characters)}
            />
            <StatCard
              label={t("settings.stats.avgTotalLatency")}
              value={ms(summary.total.avg_ms, i18n.language)}
            />
            <StatCard
              label={t("settings.stats.timeSaved.label")}
              value={
                summary.time_saved.counted > 0
                  ? duration(summary.time_saved.saved_ms, i18n.language)
                  : "–"
              }
            />
          </div>

          <div className="px-4 flex flex-wrap gap-x-4 gap-y-1 text-xs text-ink-3">
            <span>
              {t("settings.stats.kinds.dictation", {
                count: Math.max(
                  0,
                  summary.dictations -
                    summary.voice_edits -
                    summary.voice_commands,
                ),
              })}
            </span>
            <span>
              {t("settings.stats.kinds.voiceEdit", {
                count: summary.voice_edits,
              })}
            </span>
            <span>
              {t("settings.stats.kinds.voiceCommand", {
                count: summary.voice_commands,
              })}
            </span>
          </div>

          <div className="px-4 space-y-1 text-xs text-ink-3">
            {summary.time_saved.counted > 0 && (
              <p>
                {t("settings.stats.timeSaved.breakdown", {
                  typing: duration(summary.time_saved.typing_ms, i18n.language),
                  spent: duration(summary.time_saved.spent_ms, i18n.language),
                })}
              </p>
            )}
            <p>
              {t("settings.stats.timeSaved.basis", {
                cjk: fmt.format(summary.time_saved.cjk_chars_per_minute),
                other: fmt.format(summary.time_saved.other_chars_per_minute),
              })}
            </p>
            {summary.time_saved.uncounted > 0 && (
              <p>
                {t("settings.stats.timeSaved.uncounted", {
                  count: summary.time_saved.uncounted,
                })}
              </p>
            )}
          </div>

          <SpeechHabits habits={summary.habits} />

          <SettingsGroup title={t("settings.stats.stageTimings.title")}>
            <div className="px-4 py-3">
              {summary.dictations === 0 ? (
                <p className="text-sm text-text/50 py-2">
                  {t("settings.stats.noData")}
                </p>
              ) : (
                <table className="w-full text-sm">
                  <thead>
                    <tr className="text-xs text-ink-3 text-start">
                      <th className="text-start font-medium pb-2">
                        {t("settings.stats.stageTimings.stage")}
                      </th>
                      <th className="text-end font-medium pb-2">
                        {t("settings.stats.stageTimings.avg")}
                      </th>
                      <th className="text-end font-medium pb-2">
                        {t("settings.stats.stageTimings.p50")}
                      </th>
                      <th className="text-end font-medium pb-2">
                        {t("settings.stats.stageTimings.p90")}
                      </th>
                    </tr>
                  </thead>
                  <tbody className="tabular-nums">
                    {(
                      [
                        ["transcribe", summary.transcribe],
                        ["postProcess", summary.post_process],
                        ["firstToken", summary.first_token],
                        ["output", summary.output],
                        ["total", summary.total],
                      ] as const
                    ).map(([key, stage]) => (
                      <tr key={key} className="border-t border-line">
                        <td className="py-1.5">
                          {t(`settings.stats.stages.${key}`)}
                          {stage.count < summary.dictations && (
                            <span className="text-xs text-ink-3 ml-1.5">
                              ({fmt.format(stage.count)})
                            </span>
                          )}
                        </td>
                        <td className="text-end py-1.5">
                          {stage.count > 0
                            ? ms(stage.avg_ms, i18n.language)
                            : "–"}
                        </td>
                        <td className="text-end py-1.5">
                          {stage.count > 0 ? fmt.format(stage.p50_ms) : "–"}
                        </td>
                        <td className="text-end py-1.5">
                          {stage.count > 0 ? fmt.format(stage.p90_ms) : "–"}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              )}
              {summary.dictations > 0 && (
                <div className="flex gap-4 mt-3 text-xs text-ink-3">
                  <span>
                    {t("settings.stats.streamedCount", {
                      count: summary.streamed,
                    })}
                  </span>
                  <span>
                    {t("settings.stats.postProcessedCount", {
                      count: summary.post_processed,
                    })}
                  </span>
                </div>
              )}
            </div>
          </SettingsGroup>

          <SettingsGroup title={t("settings.stats.chart.title")}>
            {summary.dictations === 0 ? (
              <p className="px-4 py-3 text-sm text-text/50">
                {t("settings.stats.noData")}
              </p>
            ) : (
              <DailyChart daily={summary.daily} />
            )}
          </SettingsGroup>
        </>
      )}

      {badges && <Badges badges={badges} />}

      <SettingsGroup title={t("settings.stats.heatmap.title")}>
        {yearDaily ? (
          <ActivityHeatmap daily={yearDaily} />
        ) : (
          <p className="px-4 py-3 text-sm text-text/50">
            {t("settings.stats.noData")}
          </p>
        )}
      </SettingsGroup>

      <SettingsGroup title={t("settings.stats.learnedWords.title")}>
        <div className="px-4 py-3">
          {!learnedWords || learnedWords.length === 0 ? (
            <p className="text-sm text-text/50 py-2">
              {t("settings.stats.learnedWords.empty")}
            </p>
          ) : (
            <div className="flex flex-wrap gap-1.5">
              {learnedWords.map((event) => (
                <span
                  key={`${event.timestamp}-${event.word}`}
                  className="inline-flex items-center gap-1.5 px-2 py-1 rounded-md bg-wash border border-line text-sm"
                  title={new Date(event.timestamp * 1000).toLocaleString(
                    i18n.language,
                  )}
                >
                  <span>{event.word}</span>
                  <span className="text-xs text-ink-3">
                    {new Intl.RelativeTimeFormat(i18n.language, {
                      numeric: "auto",
                    }).format(
                      Math.round(
                        (event.timestamp * 1000 - Date.now()) / 86400000,
                      ),
                      "day",
                    )}
                  </span>
                </span>
              ))}
            </div>
          )}
        </div>
      </SettingsGroup>
    </div>
  );
};
