import React, { useMemo } from "react";
import { useTranslation } from "react-i18next";
import type { DailyStat } from "@/bindings";

interface ActivityHeatmapProps {
  /** One bucket per day, oldest first (empty days included). */
  daily: DailyStat[];
}

const CELL_SIZE = 11;
const CELL_GAP = 2;
const WEEKDAY_LABEL_WIDTH = 18;
/** Opacity steps for activity levels 1–4; level 0 uses a neutral chip. */
const LEVEL_OPACITY = [0, 0.25, 0.5, 0.75, 1];
/** Rows that get a weekday label (Monday, Wednesday, Friday). */
const LABELLED_WEEKDAYS = new Set([0, 2, 4]);

const levelOf = (dictations: number, max: number): number => {
  if (dictations <= 0 || max <= 0) return 0;
  return Math.min(4, Math.max(1, Math.ceil((dictations / max) * 4)));
};

interface Week {
  /** `YYYY-MM-DD` of the column's first day, for month labels. */
  firstDate: Date;
  /** 7 slots, oldest first; null before the range starts. */
  days: (DailyStat | null)[];
}

/**
 * GitHub-style contribution heatmap of dictation activity: one column per
 * week (Monday-first rows), one color step per activity quartile. Pure
 * rendering on top of the `daily` buckets `summarize` already produces.
 */
export const ActivityHeatmap: React.FC<ActivityHeatmapProps> = ({ daily }) => {
  const { t, i18n } = useTranslation();

  const { weeks, max, totalDictations } = useMemo(() => {
    const max = Math.max(...daily.map((d) => d.dictations), 0);
    const totalDictations = daily.reduce((sum, d) => sum + d.dictations, 0);

    // Pad the head of the range so the first day lands on its weekday row
    // (Monday-first), then slice into 7-day columns.
    const weeks: Week[] = [];
    if (daily.length > 0) {
      const first = new Date(`${daily[0].date}T00:00:00`);
      const lead = (first.getDay() + 6) % 7;
      const padded: (DailyStat | null)[] = [
        ...Array.from({ length: lead }, () => null),
        ...daily,
      ];
      for (let i = 0; i < padded.length; i += 7) {
        const days = padded.slice(i, i + 7);
        while (days.length < 7) days.push(null);
        const anchor = days.find((d): d is DailyStat => d !== null);
        const anchorDate = anchor ? new Date(`${anchor.date}T00:00:00`) : first;
        weeks.push({ firstDate: anchorDate, days });
      }
    }
    return { weeks, max, totalDictations };
  }, [daily]);

  const weekdayLabel = useMemo(() => {
    // Jan 2024 started on a Monday: label rows 0/2/4 from its first week.
    const fmt = new Intl.DateTimeFormat(i18n.language, { weekday: "narrow" });
    return [0, 2, 4].map((row) => fmt.format(new Date(2024, 0, 1 + row)));
  }, [i18n.language]);

  const monthLabel = useMemo(() => {
    const fmt = new Intl.DateTimeFormat(i18n.language, { month: "short" });
    return (d: Date) => fmt.format(d);
  }, [i18n.language]);

  if (daily.length === 0) return null;

  if (totalDictations === 0) {
    return (
      <p className="px-4 py-3 text-sm text-text/50">
        {t("settings.stats.heatmap.empty")}
      </p>
    );
  }

  const tooltip = (d: DailyStat) =>
    t("settings.stats.heatmap.tooltip", {
      date: new Date(`${d.date}T00:00:00`).toLocaleDateString(i18n.language),
      count: d.dictations,
      chars: d.characters,
    });

  return (
    <div className="px-4 py-3 space-y-2">
      <div className="overflow-x-auto">
        <div className="inline-block min-w-full">
          {/* Month labels: one per week whose month differs from the previous. */}
          <div className="flex" style={{ marginLeft: WEEKDAY_LABEL_WIDTH }}>
            {weeks.map((week, i) => {
              const showLabel =
                i === 0 ||
                week.firstDate.getMonth() !== weeks[i - 1].firstDate.getMonth();
              return (
                <div
                  key={week.firstDate.getTime() + i}
                  className="text-[10px] text-mid-gray shrink-0"
                  style={{
                    width: CELL_SIZE,
                    marginRight: CELL_GAP,
                    height: 14,
                    overflow: "visible",
                    whiteSpace: "nowrap",
                  }}
                >
                  {showLabel ? monthLabel(week.firstDate) : ""}
                </div>
              );
            })}
          </div>
          <div className="flex">
            <div
              className="flex flex-col shrink-0 mr-1"
              style={{ width: WEEKDAY_LABEL_WIDTH - 4 }}
            >
              {[0, 1, 2, 3, 4, 5, 6].map((row) => (
                <div
                  key={row}
                  className="text-[10px] text-mid-gray leading-none flex items-center"
                  style={{
                    height: CELL_SIZE,
                    marginBottom: CELL_GAP,
                  }}
                >
                  {LABELLED_WEEKDAYS.has(row) ? weekdayLabel[row / 2] : ""}
                </div>
              ))}
            </div>
            <div className="flex">
              {weeks.map((week, i) => (
                <div
                  key={i}
                  className="flex flex-col shrink-0"
                  style={{ marginRight: CELL_GAP }}
                >
                  {week.days.map((day, row) => (
                    <div
                      key={row}
                      className="rounded-[2px]"
                      style={{
                        width: CELL_SIZE,
                        height: CELL_SIZE,
                        marginBottom: CELL_GAP,
                        background:
                          day && day.dictations > 0
                            ? "var(--color-logo-primary)"
                            : "var(--color-mid-gray)",
                        opacity: day
                          ? day.dictations > 0
                            ? LEVEL_OPACITY[levelOf(day.dictations, max)]
                            : 0.15
                          : 0,
                      }}
                      title={day ? tooltip(day) : undefined}
                    />
                  ))}
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
      <div className="flex items-center gap-1 text-[10px] text-mid-gray">
        <span>{t("settings.stats.heatmap.less")}</span>
        {LEVEL_OPACITY.map((opacity, level) => (
          <span
            key={level}
            className="rounded-[2px] inline-block"
            style={{
              width: CELL_SIZE - 2,
              height: CELL_SIZE - 2,
              background:
                level === 0
                  ? "var(--color-mid-gray)"
                  : "var(--color-logo-primary)",
              opacity: level === 0 ? 0.15 : opacity,
            }}
          />
        ))}
        <span>{t("settings.stats.heatmap.more")}</span>
      </div>
    </div>
  );
};
