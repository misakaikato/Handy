import React from "react";
import { useTranslation } from "react-i18next";
import { useSettings } from "../../hooks/useSettings";
import { Input } from "../ui/Input";
import { SettingContainer } from "../ui/SettingContainer";

interface PostProcessingTimeoutProps {
  descriptionMode?: "tooltip" | "inline";
  grouped?: boolean;
}

/**
 * Timeout (seconds) applied to every post-processing LLM request. When it
 * fires — provider unreachable, HTTP error, or a stream that never produces
 * a token — the raw transcript is pasted instead of hanging.
 */
export const PostProcessingTimeout: React.FC<PostProcessingTimeoutProps> =
  React.memo(({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, resetSetting, isUpdating } =
      useSettings();

    const timeoutSecs = getSetting("post_process_timeout_secs") ?? 15;

    const handleChange = async (event: React.ChangeEvent<HTMLInputElement>) => {
      const value = parseInt(event.target.value, 10);
      if (!isNaN(value) && value >= 1 && value <= 300) {
        updateSetting("post_process_timeout_secs", value);
      }
    };

    return (
      <SettingContainer
        title={t("settings.postProcessing.timeout.title")}
        description={t("settings.postProcessing.timeout.description")}
        descriptionMode={descriptionMode}
        grouped={grouped}
        layout="horizontal"
      >
        <div className="flex items-center space-x-2">
          <Input
            type="number"
            min="1"
            max="300"
            value={timeoutSecs}
            onChange={handleChange}
            disabled={isUpdating("post_process_timeout_secs")}
            className="w-20"
            aria-label={t("settings.postProcessing.timeout.title")}
          />
          <span className="text-sm text-text">
            {t("settings.postProcessing.timeout.seconds")}
          </span>
          <button
            onClick={() => resetSetting("post_process_timeout_secs")}
            disabled={isUpdating("post_process_timeout_secs")}
            className="text-xs text-mid-gray hover:text-text underline underline-offset-2 disabled:opacity-50"
          >
            {t("settings.postProcessing.timeout.reset")}
          </button>
        </div>
      </SettingContainer>
    );
  });
PostProcessingTimeout.displayName = "PostProcessingTimeout";
