import React, { useEffect, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { useTranslation } from "react-i18next";
import { commands } from "@/bindings";
import { useSettings } from "../../hooks/useSettings";
import { Button } from "../ui/Button";
import { Input } from "../ui/Input";
import { SettingContainer } from "../ui/SettingContainer";
import { ToggleSwitch } from "../ui/ToggleSwitch";
import { ShortcutInput } from "./ShortcutInput";

const blurOnEnter = (event: React.KeyboardEvent<HTMLInputElement>) => {
  if (event.key === "Enter") event.currentTarget.blur();
};

/**
 * Voice notes: a separately bindable shortcut that records like normal
 * dictation and appends the text to today's daily note in an Obsidian vault,
 * leaving the cursor and clipboard alone.
 */
export const VoiceNoteSettings: React.FC = () => {
  const { t } = useTranslation();
  const { getSetting, updateSetting, isUpdating } = useSettings();

  const enabled = getSetting("voice_note_enabled") ?? false;
  const vaultPath = getSetting("voice_note_vault_path") ?? "";
  const section = getSetting("voice_note_section") ?? "";

  const [draftVault, setDraftVault] = useState(vaultPath);
  const [draftSection, setDraftSection] = useState(section);

  useEffect(() => {
    setDraftVault(vaultPath);
  }, [vaultPath]);

  useEffect(() => {
    setDraftSection(section);
  }, [section]);

  const handleToggle = async (nextEnabled: boolean) => {
    await updateSetting("voice_note_enabled", nextEnabled);
    if (!nextEnabled || vaultPath) return;
    const [detected] = await commands.detectObsidianVaults();
    if (detected) await updateSetting("voice_note_vault_path", detected);
  };

  const saveVault = () => {
    const trimmed = draftVault.trim();
    if (trimmed !== vaultPath) {
      updateSetting("voice_note_vault_path", trimmed || null);
    }
  };

  const chooseVault = async () => {
    let selected: string | null = null;
    try {
      selected = await open({
        multiple: false,
        directory: true,
        defaultPath: vaultPath || undefined,
      });
    } catch (error) {
      console.error("Vault folder dialog failed:", error);
    }
    if (selected) updateSetting("voice_note_vault_path", selected);
  };

  const saveSection = () => {
    const trimmed = draftSection.trim();
    if (!trimmed) {
      setDraftSection(section);
    } else if (trimmed !== section) {
      updateSetting("voice_note_section", trimmed);
    }
  };

  return (
    <>
      <ToggleSwitch
        checked={enabled}
        onChange={handleToggle}
        isUpdating={isUpdating("voice_note_enabled")}
        label={t("settings.advanced.voiceNote.title")}
        description={t("settings.advanced.voiceNote.description")}
        descriptionMode="tooltip"
        grouped={true}
      />

      {enabled && (
        <>
          <SettingContainer
            title={t("settings.advanced.voiceNote.shortcut.title")}
            description={t("settings.advanced.voiceNote.shortcut.description")}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <ShortcutInput
              shortcutId="voice_note"
              descriptionMode="tooltip"
              grouped={true}
            />
          </SettingContainer>

          <SettingContainer
            title={t("settings.advanced.voiceNote.vault.title")}
            description={t("settings.advanced.voiceNote.vault.description")}
            descriptionMode="tooltip"
            layout="stacked"
            grouped={true}
          >
            <div className="flex items-center gap-2">
              <Input
                type="text"
                className="flex-1 min-w-0"
                value={draftVault}
                onChange={(e) => setDraftVault(e.target.value)}
                onBlur={saveVault}
                onKeyDown={blurOnEnter}
                placeholder={t("settings.advanced.voiceNote.vault.placeholder")}
                variant="compact"
                disabled={isUpdating("voice_note_vault_path")}
              />
              <Button onClick={chooseVault} variant="secondary" size="md">
                {t("settings.advanced.voiceNote.vault.choose")}
              </Button>
            </div>
          </SettingContainer>

          <SettingContainer
            title={t("settings.advanced.voiceNote.section.title")}
            description={t("settings.advanced.voiceNote.section.description")}
            descriptionMode="tooltip"
            layout="horizontal"
            grouped={true}
          >
            <Input
              type="text"
              className="max-w-40"
              value={draftSection}
              onChange={(e) => setDraftSection(e.target.value)}
              onBlur={saveSection}
              onKeyDown={blurOnEnter}
              variant="compact"
              disabled={isUpdating("voice_note_section")}
            />
          </SettingContainer>
        </>
      )}
    </>
  );
};
