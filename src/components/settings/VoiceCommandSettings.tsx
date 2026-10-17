import React, { useCallback, useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { Plus, Trash2 } from "lucide-react";
import type { VoiceCommandEntry, VoiceCommandHistoryRow } from "@/bindings";
import { commands } from "@/bindings";
import { useSettings } from "../../hooks/useSettings";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { SettingContainer } from "../ui/SettingContainer";
import { Input } from "../ui/Input";
import { Button } from "../ui/Button";
import { ShortcutInput } from "./ShortcutInput";

const HISTORY_LIMIT = 20;

const STATUS_LABEL_KEY: Record<string, string> = {
  success: "settings.advanced.voiceCommand.history.status.success",
  failed: "settings.advanced.voiceCommand.history.status.failed",
  cancelled: "settings.advanced.voiceCommand.history.status.cancelled",
  no_match: "settings.advanced.voiceCommand.history.status.noMatch",
  no_command: "settings.advanced.voiceCommand.history.status.noCommand",
  llm_error: "settings.advanced.voiceCommand.history.status.llmError",
  spawn_error: "settings.advanced.voiceCommand.history.status.spawnError",
};

const STATUS_COLOR: Record<string, string> = {
  success: "text-green-500",
  failed: "text-red-400",
  cancelled: "text-mid-gray",
  no_match: "text-mid-gray",
  no_command: "text-mid-gray",
  llm_error: "text-warning",
  spawn_error: "text-red-400",
};

/** Recent voice-command executions: transcript, resolved command, outcome. */
const VoiceCommandHistory: React.FC = () => {
  const { t, i18n } = useTranslation();
  const [rows, setRows] = useState<VoiceCommandHistoryRow[] | null>(null);
  const [clearing, setClearing] = useState(false);

  const load = useCallback(async () => {
    const result = await commands.getVoiceCommandHistory(HISTORY_LIMIT);
    if (result.status === "ok") {
      setRows(result.data);
    } else {
      console.error("Failed to load voice-command history:", result.error);
    }
  }, []);

  useEffect(() => {
    load();
    // A new result notice means a fresh history row was just written.
    const unlisten = listen("voice-command-result", () => {
      load();
    });
    return () => {
      unlisten.then((fn) => fn());
    };
  }, [load]);

  const handleClear = async () => {
    setClearing(true);
    try {
      const result = await commands.clearVoiceCommandHistory();
      if (result.status === "ok") {
        setRows([]);
      }
    } finally {
      setClearing(false);
    }
  };

  const relativeTime = new Intl.RelativeTimeFormat(i18n.language, {
    numeric: "auto",
  });

  return (
    <SettingContainer
      title={t("settings.advanced.voiceCommand.history.title")}
      description={t("settings.advanced.voiceCommand.history.description")}
      descriptionMode="tooltip"
      layout="stacked"
      grouped={true}
    >
      <div className="space-y-1.5">
        {!rows || rows.length === 0 ? (
          <p className="text-sm text-mid-gray">
            {t("settings.advanced.voiceCommand.history.empty")}
          </p>
        ) : (
          <>
            {rows.map((row) => (
              <div
                key={row.id}
                className="flex items-baseline gap-2 rounded-md border border-mid-gray/20 px-2.5 py-1.5"
              >
                <span
                  className={`shrink-0 text-xs ${STATUS_COLOR[row.status] ?? "text-mid-gray"}`}
                >
                  {t(STATUS_LABEL_KEY[row.status] ?? "", {
                    defaultValue: row.status,
                  })}
                </span>
                <span className="min-w-0 flex-1">
                  <span
                    className="block truncate text-sm"
                    title={row.transcript}
                  >
                    {row.transcript}
                  </span>
                  {row.command && (
                    <span
                      className="block truncate font-mono text-xs text-mid-gray"
                      title={row.command}
                    >
                      {row.command}
                      {row.exit_code !== null && row.exit_code !== 0
                        ? ` (exit ${row.exit_code})`
                        : ""}
                    </span>
                  )}
                </span>
                <span
                  className="shrink-0 text-xs text-mid-gray"
                  title={new Date(row.timestamp * 1000).toLocaleString(
                    i18n.language,
                  )}
                >
                  {relativeTime.format(
                    Math.round((row.timestamp * 1000 - Date.now()) / 60000),
                    "minute",
                  )}
                </span>
              </div>
            ))}
            <div className="pt-1">
              <Button
                onClick={handleClear}
                variant="secondary"
                size="sm"
                disabled={clearing}
              >
                {t("settings.advanced.voiceCommand.history.clear")}
              </Button>
            </div>
          </>
        )}
      </div>
    </SettingContainer>
  );
};

/** Props of one editable row (an entry plus its UI-only dirty bookkeeping). */
interface DraftEntry {
  id: string;
  phrase: string;
  command: string;
  skip_confirmation: boolean;
}

const toDraft = (entry: VoiceCommandEntry): DraftEntry => ({
  ...entry,
  skip_confirmation: entry.skip_confirmation ?? false,
});

const nextId = () =>
  `voice-command-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;

/**
 * Voice commands: a separately bindable shortcut that records like normal
 * dictation, transcribes, and executes the speech as a shell command —
 * either from a user-defined phrase→command list (exact / contains /
 * pinyin-fuzzy matching) or generated by the post-processing LLM.
 */
export const VoiceCommandSettings: React.FC = () => {
  const { t } = useTranslation();
  const { getSetting, updateSetting, isUpdating } = useSettings();
  const [entries, setEntries] = useState<DraftEntry[]>([]);
  const [serialized, setSerialized] = useState("");

  const enabled = getSetting("voice_command_enabled") ?? false;
  const fallbackLlm = getSetting("voice_command_fallback_llm") ?? true;
  const confirmEnabled = getSetting("voice_command_confirm") ?? true;
  const savedEntries = getSetting("voice_command_entries") ?? [];

  // Local drafts reset whenever the persisted list changes underneath.
  useEffect(() => {
    const drafts = savedEntries.map(toDraft);
    setEntries(drafts);
    setSerialized(JSON.stringify(drafts));
  }, [JSON.stringify(savedEntries)]);

  const dirty = JSON.stringify(entries) !== serialized;

  const updateEntry = (id: string, patch: Partial<DraftEntry>) => {
    setEntries((current) =>
      current.map((entry) =>
        entry.id === id ? { ...entry, ...patch } : entry,
      ),
    );
  };

  const addEntry = () => {
    setEntries((current) => [
      ...current,
      { id: nextId(), phrase: "", command: "", skip_confirmation: false },
    ]);
  };

  const removeEntry = (id: string) => {
    setEntries((current) => current.filter((entry) => entry.id !== id));
  };

  const saveEntries = () => {
    const cleaned = entries
      .map((entry) => ({
        ...entry,
        phrase: entry.phrase.trim(),
        command: entry.command.trim(),
      }))
      .filter((entry) => entry.phrase !== "" && entry.command !== "");
    updateSetting("voice_command_entries", cleaned);
  };

  return (
    <>
      <ToggleSwitch
        checked={enabled}
        onChange={(nextEnabled) =>
          updateSetting("voice_command_enabled", nextEnabled)
        }
        isUpdating={isUpdating("voice_command_enabled")}
        label={t("settings.advanced.voiceCommand.title")}
        description={t("settings.advanced.voiceCommand.description")}
        descriptionMode="tooltip"
        grouped={true}
      />

      {enabled && (
        <>
          <SettingContainer
            title={t("settings.advanced.voiceCommand.shortcut.title")}
            description={t(
              "settings.advanced.voiceCommand.shortcut.description",
            )}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <ShortcutInput
              shortcutId="voice_command"
              descriptionMode="tooltip"
              grouped={true}
            />
          </SettingContainer>

          <ToggleSwitch
            checked={fallbackLlm}
            onChange={(nextEnabled) =>
              updateSetting("voice_command_fallback_llm", nextEnabled)
            }
            isUpdating={isUpdating("voice_command_fallback_llm")}
            label={t("settings.advanced.voiceCommand.fallbackLlm.title")}
            description={t(
              "settings.advanced.voiceCommand.fallbackLlm.description",
            )}
            descriptionMode="tooltip"
            grouped={true}
          />

          <ToggleSwitch
            checked={confirmEnabled}
            onChange={(nextEnabled) =>
              updateSetting("voice_command_confirm", nextEnabled)
            }
            isUpdating={isUpdating("voice_command_confirm")}
            label={t("settings.advanced.voiceCommand.confirm.title")}
            description={t(
              "settings.advanced.voiceCommand.confirm.description",
            )}
            descriptionMode="tooltip"
            grouped={true}
          />

          <SettingContainer
            title={t("settings.advanced.voiceCommand.entries.title")}
            description={t(
              "settings.advanced.voiceCommand.entries.description",
            )}
            descriptionMode="tooltip"
            layout="stacked"
            grouped={true}
          >
            <div className="space-y-3">
              {entries.length === 0 && (
                <p className="text-sm text-mid-gray">
                  {t("settings.advanced.voiceCommand.entries.empty")}
                </p>
              )}

              {entries.map((entry) => (
                <div
                  key={entry.id}
                  className="flex flex-col gap-2 rounded-md border border-mid-gray/20 p-3 sm:flex-row sm:items-center"
                >
                  <Input
                    type="text"
                    value={entry.phrase}
                    onChange={(e) =>
                      updateEntry(entry.id, { phrase: e.target.value })
                    }
                    placeholder={t(
                      "settings.advanced.voiceCommand.entries.phrasePlaceholder",
                    )}
                    variant="compact"
                    className="flex-1"
                    aria-label={t(
                      "settings.advanced.voiceCommand.entries.phraseLabel",
                    )}
                  />
                  <span className="hidden text-mid-gray sm:inline">→</span>
                  <Input
                    type="text"
                    value={entry.command}
                    onChange={(e) =>
                      updateEntry(entry.id, { command: e.target.value })
                    }
                    placeholder={t(
                      "settings.advanced.voiceCommand.entries.commandPlaceholder",
                    )}
                    variant="compact"
                    className="flex-1 font-mono text-xs"
                    aria-label={t(
                      "settings.advanced.voiceCommand.entries.commandLabel",
                    )}
                  />
                  <label className="flex shrink-0 items-center gap-1.5 text-xs text-mid-gray">
                    <input
                      type="checkbox"
                      checked={entry.skip_confirmation}
                      onChange={(e) =>
                        updateEntry(entry.id, {
                          skip_confirmation: e.target.checked,
                        })
                      }
                      className="h-3.5 w-3.5 accent-current"
                    />
                    {t("settings.advanced.voiceCommand.entries.noConfirm")}
                  </label>
                  <button
                    onClick={() => removeEntry(entry.id)}
                    className="shrink-0 rounded p-1 text-mid-gray transition-colors hover:text-red-500"
                    aria-label={t(
                      "settings.advanced.voiceCommand.entries.delete",
                    )}
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </div>
              ))}

              <div className="flex gap-2 pt-1">
                <Button onClick={addEntry} variant="secondary" size="md">
                  <span className="flex items-center gap-1.5">
                    <Plus className="h-4 w-4" />
                    {t("settings.advanced.voiceCommand.entries.add")}
                  </span>
                </Button>
                <Button
                  onClick={saveEntries}
                  variant="primary"
                  size="md"
                  disabled={!dirty || isUpdating("voice_command_entries")}
                >
                  {t("settings.advanced.voiceCommand.entries.save")}
                </Button>
              </div>
              <p className="text-xs text-mid-gray">
                {t("settings.advanced.voiceCommand.entries.paramsHint")}
              </p>
            </div>
          </SettingContainer>

          <VoiceCommandHistory />
        </>
      )}
    </>
  );
};
