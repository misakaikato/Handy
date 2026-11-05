import React from "react";
import { useTranslation } from "react-i18next";
import {
  Flame,
  Hourglass,
  type LucideIcon,
  Mic,
  Moon,
  ScrollText,
  Sparkles,
} from "lucide-react";
import type { Badge, BadgeId } from "@/bindings";
import { SettingsGroup } from "../../ui/SettingsGroup";

const BADGE_ICONS: Record<BadgeId, LucideIcon> = {
  week_streak: Flame,
  hundred_thousand_chars: ScrollText,
  thousand_dictations: Mic,
  night_owl: Moon,
  clean_talker: Sparkles,
  hour_saved: Hourglass,
};

export const Badges: React.FC<{ badges: Badge[] }> = ({ badges }) => {
  const { t, i18n } = useTranslation();
  const fmt = new Intl.NumberFormat(i18n.language, {
    maximumFractionDigits: 0,
  });

  return (
    <SettingsGroup
      title={t("settings.stats.badges.title")}
      description={t("settings.stats.badges.description")}
    >
      <ul className="grid grid-cols-1 sm:grid-cols-2 gap-x-6 gap-y-4 p-4">
        {badges.map(({ id, progress, target, unlocked }) => {
          const Icon = BADGE_ICONS[id];
          const title = t(`settings.stats.badges.items.${id}.title`);
          return (
            <li key={id} className="flex gap-3 min-w-0">
              <Icon
                size={20}
                aria-hidden
                className={`shrink-0 mt-0.5 ${unlocked ? "text-logo-primary" : "text-ink-3"}`}
              />
              <div className="flex-1 min-w-0 space-y-1">
                <p
                  className={`text-sm font-medium ${unlocked ? "" : "text-ink-2"}`}
                >
                  {title}
                </p>
                <p className="text-xs text-ink-3">
                  {t(`settings.stats.badges.items.${id}.description`, {
                    target: fmt.format(target),
                  })}
                </p>
                <div
                  role="progressbar"
                  aria-label={title}
                  aria-valuemin={0}
                  aria-valuemax={target}
                  aria-valuenow={progress}
                  className="h-1 rounded-full bg-wash overflow-hidden"
                >
                  <div
                    className={`h-full rounded-full ${unlocked ? "bg-logo-primary" : "bg-ink-3"}`}
                    style={{ width: `${(progress / target) * 100}%` }}
                  />
                </div>
                <p className="text-xs text-ink-3 tabular-nums">
                  {unlocked
                    ? t("settings.stats.badges.unlocked")
                    : `${fmt.format(progress)} / ${fmt.format(target)}`}
                </p>
              </div>
            </li>
          );
        })}
      </ul>
    </SettingsGroup>
  );
};
