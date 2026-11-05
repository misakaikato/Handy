import React from "react";
import { useTranslation } from "react-i18next";
import type { SpeechHabits as SpeechHabitsData } from "@/bindings";
import { SettingsGroup } from "../../ui/SettingsGroup";
import { StatCard } from "./StatCard";

const hourRange = (hour: number) => {
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(hour)}:00–${pad(hour + 1)}:00`;
};

/** Filler words the cleanup removed, when they cluster, and the fastest take. */
export const SpeechHabits: React.FC<{ habits: SpeechHabitsData }> = ({
  habits,
}) => {
  const { t, i18n } = useTranslation();
  const fmt = new Intl.NumberFormat(i18n.language, {
    maximumFractionDigits: 0,
  });

  return (
    <SettingsGroup
      title={t("settings.stats.habits.title")}
      description={t("settings.stats.habits.description")}
    >
      <div className="flex flex-wrap divide-x divide-line">
        <StatCard
          label={t("settings.stats.habits.fillers")}
          value={habits.compared > 0 ? fmt.format(habits.fillers_removed) : "–"}
        />
        <StatCard
          label={t("settings.stats.habits.peakHour")}
          value={habits.peak_hour === null ? "–" : hourRange(habits.peak_hour)}
        />
        <StatCard
          label={t("settings.stats.habits.fastest")}
          value={
            habits.fastest_chars_per_minute === null
              ? "–"
              : t("settings.stats.habits.charsPerMinute", {
                  count: habits.fastest_chars_per_minute,
                })
          }
        />
      </div>
      {habits.top_fillers.length > 0 && (
        <div className="px-4 py-3 flex flex-wrap gap-1.5">
          {habits.top_fillers.map(({ word, count }) => (
            <span
              key={word}
              className="inline-flex items-center gap-1.5 px-2 py-1 rounded-md bg-wash border border-line text-sm"
            >
              <span>{word}</span>
              <span className="text-xs text-ink-3 tabular-nums">
                {fmt.format(count)}
              </span>
            </span>
          ))}
        </div>
      )}
      <div className="px-4 py-3 space-y-1 text-xs text-ink-3">
        {habits.compared > 0 ? (
          <p>
            {t("settings.stats.habits.compared", { count: habits.compared })}
          </p>
        ) : (
          <p>{t("settings.stats.habits.nothingToCompare")}</p>
        )}
        {habits.not_compared > 0 && (
          <p>
            {t("settings.stats.habits.notCompared", {
              count: habits.not_compared,
            })}
          </p>
        )}
      </div>
    </SettingsGroup>
  );
};
