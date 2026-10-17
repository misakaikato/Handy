import React, { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useTranslation } from "react-i18next";
import { commands } from "@/bindings";
import "./VoiceCommandConfirm.css";

/** Payload of the backend's `voice-command-confirm` event. */
interface ConfirmEvent {
  id: number;
  command: string;
  source: "entry" | "llm" | string;
  timeout_secs: number;
}

/** Payload of the backend's `voice-command-result` event. */
export interface VoiceCommandResultPayload {
  status:
    | "success"
    | "failed"
    | "cancelled"
    | "no_match"
    | "no_command"
    | "llm_error"
    | "spawn_error"
    | string;
  command: string | null;
  source: "entry" | "llm" | null;
  exit_code: number | null;
  stderr_first_line: string | null;
  error: string | null;
  latency_ms: number;
}

/**
 * Confirmation card for voice commands: shows the command about to run with
 * 运行 / 取消 buttons, Enter/Esc keys, and a countdown that auto-cancels.
 * The same window doubles as the short result notice after execution.
 * Visibility is driven by the backend (it shows/hides the window).
 */
const VoiceCommandConfirm: React.FC = () => {
  const { t } = useTranslation();
  const [confirm, setConfirm] = useState<ConfirmEvent | null>(null);
  const [result, setResult] = useState<VoiceCommandResultPayload | null>(null);
  const [remaining, setRemaining] = useState<number | null>(null);
  const timerRef = useRef<ReturnType<typeof setInterval>>();
  const idRef = useRef<number | null>(null);

  const resolve = (run: boolean) => {
    const id = idRef.current;
    idRef.current = null;
    setConfirm(null);
    setRemaining(null);
    if (id !== null) {
      commands.resolveVoiceCommandConfirmation(id, run).catch((error) => {
        console.error("Failed to resolve voice command confirmation:", error);
      });
    }
  };

  // Enter runs, Escape cancels. The window takes focus when shown, so these
  // arrive here and nowhere else.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Enter") {
        event.preventDefault();
        resolve(true);
      } else if (event.key === "Escape") {
        event.preventDefault();
        resolve(false);
      }
    };
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, []);

  useEffect(() => {
    const setup = async () => {
      const unlistenConfirm = await listen<ConfirmEvent>(
        "voice-command-confirm",
        (event) => {
          setResult(null);
          setConfirm(event.payload);
          idRef.current = event.payload.id;
          setRemaining(event.payload.timeout_secs);
        },
      );

      const unlistenResult = await listen<VoiceCommandResultPayload>(
        "voice-command-result",
        (event) => {
          // A result supersedes any pending confirmation UI.
          idRef.current = null;
          setConfirm(null);
          setRemaining(null);
          setResult(event.payload);
        },
      );

      return () => {
        unlistenConfirm();
        unlistenResult();
      };
    };
    setup();
  }, []);

  // Countdown to auto-cancel; mirrors the backend's own timeout so the UI
  // never shows a stale card. Re-runs on every tick, which re-arms the
  // interval and lets the `<= 0` branch fire.
  useEffect(() => {
    clearInterval(timerRef.current);
    if (confirm === null || remaining === null) return;
    if (remaining <= 0) {
      resolve(false);
      return;
    }
    timerRef.current = setInterval(() => {
      setRemaining((current) => (current === null ? null : current - 1));
    }, 1000);
    return () => clearInterval(timerRef.current);
  }, [confirm?.id, remaining]);

  if (result !== null) {
    const failed =
      result.status === "failed" ||
      result.status === "spawn_error" ||
      result.status === "llm_error";
    return (
      <div className="vc-card" role="status">
        <div className={`vc-result-icon ${failed ? "error" : "ok"}`}>
          {failed ? "✕" : "✓"}
        </div>
        <div className="vc-result-body">
          <span className="vc-result-title">
            {failed
              ? t("voiceCommand.result.failed")
              : t(`voiceCommand.result.${result.status}`, {
                  defaultValue: t("voiceCommand.result.success"),
                })}
          </span>
          {result.stderr_first_line && (
            <span className="vc-result-detail" dir="auto">
              {result.stderr_first_line}
            </span>
          )}
          {!result.stderr_first_line && result.error && (
            <span className="vc-result-detail" dir="auto">
              {result.error}
            </span>
          )}
        </div>
      </div>
    );
  }

  if (confirm === null) {
    return null;
  }

  return (
    <div className="vc-card" role="alertdialog" aria-modal="false">
      <div className="vc-main">
        <div className="vc-head">
          <span className="vc-title">{t("voiceCommand.confirm.title")}</span>
          <span className="vc-source">
            {confirm.source === "llm"
              ? t("voiceCommand.confirm.sourceLlm")
              : t("voiceCommand.confirm.sourceEntry")}
          </span>
          {remaining !== null && (
            <span className="vc-countdown">
              {t("voiceCommand.confirm.countdown", { seconds: remaining })}
            </span>
          )}
        </div>
        <code className="vc-command" dir="ltr">
          {confirm.command}
        </code>
      </div>
      <div className="vc-actions">
        <button className="vc-btn primary" onClick={() => resolve(true)}>
          {t("voiceCommand.confirm.run")}
        </button>
        <button className="vc-btn" onClick={() => resolve(false)}>
          {t("voiceCommand.confirm.cancel")}
        </button>
      </div>
    </div>
  );
};

export default VoiceCommandConfirm;
