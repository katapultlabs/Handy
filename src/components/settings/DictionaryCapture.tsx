import React from "react";
import { useTranslation } from "react-i18next";
import { type } from "@tauri-apps/plugin-os";
import { useSettings } from "../../hooks/useSettings";
import { ToggleSwitch } from "../ui/ToggleSwitch";

interface SectionProps {
  descriptionMode?: "inline" | "tooltip";
  grouped?: boolean;
}

/**
 * In-place capture: after a paste, watch the field for the user's edits and
 * learn corrections from them. macOS only (Accessibility API).
 */
export const DictionaryCaptureToggle: React.FC<SectionProps> = React.memo(
  ({ descriptionMode = "tooltip", grouped = false }) => {
    const { t } = useTranslation();
    const { getSetting, updateSetting, isUpdating } = useSettings();
    const enabled = getSetting("dictionary_capture_enabled") || false;

    if (type() !== "macos") return null;

    return (
      <ToggleSwitch
        checked={enabled}
        onChange={(v) => updateSetting("dictionary_capture_enabled", v)}
        isUpdating={isUpdating("dictionary_capture_enabled")}
        label={t("settings.advanced.dictionary.captureLabel")}
        description={t("settings.advanced.dictionary.captureDescription")}
        descriptionMode={descriptionMode}
        grouped={grouped}
      />
    );
  },
);
