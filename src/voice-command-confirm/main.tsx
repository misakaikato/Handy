import React from "react";
import { listen } from "@tauri-apps/api/event";
import ReactDOM from "react-dom/client";
import VoiceCommandConfirm from "./VoiceCommandConfirm";
import {
  applyTheme,
  getStoredTheme,
  syncThemeFromSettings,
} from "@/lib/utils/theme";
import type { Theme } from "@/bindings";
import "@/i18n";

// A separate webview from the settings window (same dance as the recording
// overlay): apply the last-known theme, reconcile with the persisted setting,
// then follow live changes.
applyTheme(getStoredTheme());
syncThemeFromSettings();
listen<Theme>("theme-changed", (event) => applyTheme(event.payload));

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <VoiceCommandConfirm />
  </React.StrictMode>,
);
