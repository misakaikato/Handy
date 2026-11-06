import React, { useMemo } from "react";
import { useTranslation } from "react-i18next";
import type { DailyStat } from "@/bindings";

interface ActivityHeatmapProps {
  /** One bucket per day, oldest first (empty days included). */
  daily: DailyStat[];
}

const CELL_GAP = 2;
const LEGEND_CELL_SIZE = 9;
/** Wide enough for a short weekday name in any app language. */
const WEEKDAY_LABEL_WIDTH = 30;
/** A month label needs this many columns of room at the narrowest window. */
const MIN_MONTH_LABEL_WEEKS = 3;
/** Opacity steps for activity levels 1–4; level 0 uses a neutral chip. */
const LEVEL_OPACITY = [0, 0.25, 0.5, 0.75, 1];
/** Rows that get a weekday label (Monday, Wednesday, Friday). */
const LABELLED_WEEKDAYS = [0, 2, 4];

const levelOf = (dictations: number, max: number): number => {
  if (dictations <= 0 || max <= 0) return 0;
  return Math.min(4, Math.max(1, Math.ceil((dictations / max) * 4)));
};

interface MonthLabel {
  date: Date;
  /** Index of the week the month starts in. */
  start: number;
  weeks: number;
}

interface Week {
  /** `YYYY-MM-DD` of the column's first day, for month labels. */
  firstDate: Date;
  /** 7 slots, oldest first; null before the range starts. */
  days: (DailyStat | null)[];
}

/**
 * One label per month, over the weeks it starts. A partial month at either end
 * of the range is too narrow to hold its name, so it goes without one.
 */
const monthLabelsOf = (weeks: Week[]): MonthLabel[] => {
  const starts = weeks.flatMap((week, i) =>
    i === 0 || week.firstDate.getMonth() !== weeks[i - 1].firstDate.getMonth()
      ? [i]
      : [],
  );
  return starts
    .map((start, i) => ({
      date: weeks[start].firstDate,
      start,
      weeks: (starts[i + 1] ?? weeks.length) - start,
    }))
    .filter((label) => label.weeks >= MIN_MONTH_LABEL_WEEKS);
};

/**
 * GitHub-style contribution heatmap of dictation activity: one column per
 * week (Monday-first rows), one color step per activity quartile. Columns share
 * the available width, so the whole year always fits. Pure rendering on top of
 * the `daily` buckets `summarize` already produces.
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

  const monthLabels = useMemo(() => monthLabelsOf(weeks), [weeks]);

  const weekdayLabel = useMemo(() => {
    // Jan 2024 started on a Monday, so its first week gives each row's name.
    const fmt = new Intl.DateTimeFormat(i18n.language, { weekday: "short" });
    return (row: number) => fmt.format(new Date(2024, 0, 1 + row));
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
      <div
        className="grid"
        style={{
          gridTemplateColumns: `${WEEKDAY_LABEL_WIDTH}px repeat(${weeks.length}, minmax(0, 1fr))`,
          gap: CELL_GAP,
        }}
      >
        {monthLabels.map((label) => (
          <div
            key={label.start}
            className="text-[10px] leading-none text-ink-3 whitespace-nowrap pb-1"
            style={{
              gridRow: 1,
              gridColumn: `${label.start + 2} / span ${label.weeks}`,
            }}
          >
            {monthLabel(label.date)}
          </div>
        ))}
        {LABELLED_WEEKDAYS.map((row) => (
          // Out of flow: on a narrow window a cell is shorter than this text,
          // and the text must not stretch its row.
          <div
            key={row}
            className="relative"
            style={{ gridRow: row + 2, gridColumn: 1 }}
          >
            <span className="absolute inset-y-0 left-0 flex items-center text-[10px] leading-none text-ink-3 whitespace-nowrap">
              {weekdayLabel(row)}
            </span>
          </div>
        ))}
        {weeks.flatMap((week, column) =>
          week.days.map((day, row) =>
            day ? (
              <div
                key={day.date}
                className="rounded-[2px] aspect-square"
                style={{
                  gridRow: row + 2,
                  gridColumn: column + 2,
                  background:
                    day.dictations > 0
                      ? "var(--color-logo-primary)"
                      : "var(--color-mid-gray)",
                  opacity:
                    day.dictations > 0
                      ? LEVEL_OPACITY[levelOf(day.dictations, max)]
                      : 0.15,
                }}
                title={tooltip(day)}
              />
            ) : null,
          ),
        )}
      </div>
      <div className="flex items-center gap-1 text-[10px] text-ink-3">
        <span>{t("settings.stats.heatmap.less")}</span>
        {LEVEL_OPACITY.map((opacity, level) => (
          <span
            key={level}
            className="rounded-[2px] inline-block"
            style={{
              width: LEGEND_CELL_SIZE,
              height: LEGEND_CELL_SIZE,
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
