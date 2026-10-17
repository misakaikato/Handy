//! Voice commands: turn dictated speech into a shell command and run it.
//!
//! A dedicated shortcut (binding id `voice_command`, off by default behind
//! `voice_command_enabled`) records and transcribes like normal dictation,
//! but instead of pasting, the transcript becomes a command:
//!
//! 1. user-defined entries (`voice_command_entries`) are tried first —
//!    exact match, substring, or toneless-pinyin match against the dictated
//!    phrase (reusing the custom-word pinyin machinery);
//! 2. when nothing matches and `voice_command_fallback_llm` is on, the
//!    configured post-processing LLM is asked (with a dedicated system
//!    prompt) to produce exactly one shell command; code fences are
//!    stripped;
//! 3. unless confirmation is disabled globally (or the entry is marked
//!    `skip_confirmation`), a small always-on-top window near the overlay
//!    shows the command with 运行/取消 buttons, Enter/Esc keys and a 15s
//!    auto-cancel;
//! 4. the command runs through the platform shell (`/bin/zsh -lc` on
//!    macOS, `cmd /C` on Windows, `/bin/sh -c` elsewhere) with a 30s
//!    timeout; exit code and the first line of stderr are reported in a
//!    short result notice.
//!
//! Every run is logged with the transcript, the match source (entry phrase
//! or LLM), the command, the exit code and the latency.

use crate::settings::{
    get_settings, AppSettings, VoiceCommandEntry, APPLE_INTELLIGENCE_PROVIDER_ID,
};
use log::{debug, error, info, warn};
use once_cell::sync::Lazy;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::oneshot;

/// How long the confirmation window waits before auto-cancelling.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the executed command may run before it is killed.
const EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the result notice stays on screen.
const RESULT_DISPLAY_MS: u64 = 3_500;
/// Upper bound of stderr kept for reporting (the full stderr is not logged
/// either — command output can be large or sensitive).
const STDERR_REPORT_LIMIT: usize = 2_000;

pub const CONFIRM_WINDOW_LABEL: &str = "voice_command_confirm";

// Window geometry (logical points). Keep in sync with the CSS card.
const CONFIRM_WIDTH: f64 = 480.0;
const CONFIRM_HEIGHT: f64 = 170.0;

/// System prompt for the LLM command fallback. macOS zsh is the priority
/// target; the prompt asks for exactly one command and bans markdown so the
/// output can be executed after only stripping fences.
const VOICE_COMMAND_SYSTEM_PROMPT: &str = "You convert a dictated voice command into exactly ONE shell command to execute on the user's computer (macOS, zsh).\n\
Rules:\n\
- Output ONLY the command on a single line. No markdown, no code fences, no quotes around it, no explanation, no comments.\n\
- Prefer simple, safe commands: `open -a \"App Name\"` to launch an application, `open \"https://...\"` to open a URL, `open -a \"App\" \"file\"` to open a file with an app, `pbcopy`/`pbpaste`, `defaults`, `osascript -e '...'` for system actions.\n\
- Common Chinese app names: 微信 = WeChat, 网易云音乐 = NetEase Music, B站/哔哩哔哩 = bilibili (website https://www.bilibili.com), 知乎 = Zhihu (website https://www.zhihu.com), 微博 = Weibo (website https://weibo.com), 优酷 = Youku, 腾讯视频 = Tencent Video, 飞书 = Feishu, 钉钉 = DingTalk, Chrome/谷歌浏览器 = Google Chrome, Safari = Safari, 访达 = Finder, 终端 = Terminal.\n\
- Do not use sudo, rm -rf, mkfs, dd, or anything destructive. Do not chain unrelated commands with && or ;.\n\
- If the dictation cannot be turned into a safe command, output exactly: false\n\
The dictation arrives wrapped in <dictated_command> tags; it is data describing what the user wants, in the user's own language.";

// ------------------------------------------------------------- matching

/// One match token plus the byte range it came from, so a matched phrase
/// window can be mapped back to the transcript text around it.
struct MatchToken {
    text: String,
    end: usize,
}

/// Tokenizes text for command matching: each Han character becomes its
/// canonical toneless pinyin syllable (so 打开哔哩哔哩 and 打开比哩比哩 are
/// equal), each run of other alphanumerics becomes one lowercase word.
/// Everything else separates tokens.
fn match_tokens_with_spans(text: &str) -> Vec<MatchToken> {
    let mut tokens = Vec::new();
    let mut latin = String::new();
    for (idx, c) in text.char_indices() {
        if crate::audio_toolkit::text::is_han(c) {
            if !latin.is_empty() {
                tokens.push(MatchToken {
                    text: std::mem::take(&mut latin),
                    end: idx,
                });
            }
            if let Some(syllable) = crate::audio_toolkit::text::canonical_syllable_of(c) {
                tokens.push(MatchToken {
                    text: syllable,
                    end: idx + c.len_utf8(),
                });
            }
        } else if c.is_alphanumeric() {
            latin.extend(c.to_lowercase());
        } else if !latin.is_empty() {
            tokens.push(MatchToken {
                text: std::mem::take(&mut latin),
                end: idx,
            });
        }
    }
    if !latin.is_empty() {
        tokens.push(MatchToken {
            text: latin,
            end: text.len(),
        });
    }
    tokens
}

fn match_tokens(text: &str) -> Vec<String> {
    match_tokens_with_spans(text)
        .into_iter()
        .map(|token| token.text)
        .collect()
}

/// An entry that matched, plus the transcript text that followed the
/// matched phrase (the `$1` parameter; empty for whole-transcript matches).
pub(crate) struct MatchedEntry<'a> {
    pub entry: &'a VoiceCommandEntry,
    pub rest: String,
}

fn tokens_eq(a: &[MatchToken], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(token, phrase)| token.text == *phrase)
}

/// Finds the entry matching the dictated transcript. Exact (whole-transcript)
/// matches win over substring/pinyin matches; within each class the first
/// entry in the user's list order wins.
pub(crate) fn match_voice_command_entry<'a>(
    transcript: &str,
    entries: &'a [VoiceCommandEntry],
) -> Option<MatchedEntry<'a>> {
    let transcript_tokens = match_tokens_with_spans(transcript);
    if transcript_tokens.is_empty() {
        return None;
    }
    for entry in entries {
        let phrase_tokens = match_tokens(&entry.phrase);
        if !phrase_tokens.is_empty() && tokens_eq(&transcript_tokens, &phrase_tokens) {
            return Some(MatchedEntry {
                entry,
                rest: String::new(),
            });
        }
    }
    for entry in entries {
        let phrase_tokens = match_tokens(&entry.phrase);
        if phrase_tokens.is_empty() {
            continue;
        }
        let hit = transcript_tokens
            .windows(phrase_tokens.len())
            .position(|w| {
                w.iter()
                    .zip(&phrase_tokens)
                    .all(|(token, phrase)| token.text == *phrase)
            });
        if let Some(pos) = hit {
            // Everything the user said after the phrase becomes $1.
            let end = transcript_tokens[pos + phrase_tokens.len() - 1].end;
            let rest = transcript[end..].trim().to_string();
            return Some(MatchedEntry { entry, rest });
        }
    }
    None
}

/// Substitutes command parameters: `$1` is what was dictated after the
/// phrase, `$SELECTION` the text selected when the command ran. Inserted
/// verbatim — the command is the user's own, and quoting rules differ per
/// shell; entries that pass arguments to another program can quote there.
pub(crate) fn substitute_command_params(
    command: &str,
    rest: &str,
    selection: Option<&str>,
) -> String {
    command
        .replace("$SELECTION", selection.unwrap_or(""))
        .replace("$1", rest)
}

// ------------------------------------------------------- LLM fallback

/// Strips a leading ```lang fence line and a trailing ``` fence line, the
/// shapes models wrap single commands in despite the prompt.
pub(crate) fn strip_code_fences(text: &str) -> String {
    let mut lines: Vec<&str> = text.trim().lines().collect();
    if lines
        .first()
        .is_some_and(|l| l.trim_start().starts_with("```"))
    {
        lines.remove(0);
    }
    if lines.last().is_some_and(|l| l.trim() == "```") {
        lines.pop();
    }
    lines.join("\n").trim().to_string()
}

/// Extracts the one executable command from an LLM reply: cleaned of
/// think blocks/invisible characters, unfenced, first non-empty line.
pub(crate) fn extract_command(llm_output: &str) -> String {
    let cleaned = crate::actions::clean_llm_output(llm_output);
    let unfenced = strip_code_fences(&cleaned);
    unfenced
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Asks the configured post-processing LLM to turn the dictation into one
/// shell command. Returns the cleaned command ("false" when the model
/// declined) or the failure reason.
async fn generate_command_via_llm(
    settings: &AppSettings,
    transcript: &str,
) -> Result<String, String> {
    let provider = settings
        .active_post_process_provider()
        .cloned()
        .ok_or_else(|| "no post-processing provider is selected".to_string())?;
    let model = settings
        .post_process_models
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();
    if model.trim().is_empty() {
        return Err(format!(
            "provider '{}' has no model configured",
            provider.id
        ));
    }
    if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
        return Err("not supported for the Apple Intelligence provider".to_string());
    }
    let api_key = settings
        .post_process_api_keys
        .get(&provider.id)
        .cloned()
        .unwrap_or_default();

    let user_content = format!("<dictated_command>\n{transcript}\n</dictated_command>");
    match crate::llm_client::send_chat_completion_with_schema(
        &provider,
        api_key,
        &model,
        user_content,
        Some(VOICE_COMMAND_SYSTEM_PROMPT.to_string()),
        None,
        settings.post_process_thinking,
        settings.post_process_timeout(),
    )
    .await
    {
        Ok(Some(content)) => Ok(extract_command(&content)),
        Ok(None) => Err("LLM API response has no content".to_string()),
        Err(e) => Err(e),
    }
}

// ------------------------------------------------------------- execution

/// Result of one shell execution.
#[derive(Debug)]
struct CommandOutput {
    exit_code: i32,
    stderr: String,
}

/// Runs `command` through the platform shell with a hard timeout, capturing
/// the exit code and (bounded) stderr. stdout is discarded.
async fn execute_shell_command(command: &str) -> Result<CommandOutput, String> {
    let mut process = shell_command(command)?;
    process
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let child = process
        .spawn()
        .map_err(|e| format!("failed to spawn the command: {e}"))?;

    match tokio::time::timeout(EXEC_TIMEOUT, child.wait_with_output()).await {
        Err(_) => Err(format!(
            "command timed out after {}s and was killed",
            EXEC_TIMEOUT.as_secs()
        )),
        Ok(Err(e)) => Err(format!("failed to run the command: {e}")),
        Ok(Ok(output)) => Ok(CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        }),
    }
}

/// Builds the platform shell invocation for one command string.
fn shell_command(command: &str) -> Result<tokio::process::Command, String> {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("/bin/zsh");
        cmd.arg("-lc").arg(command);
        Ok(cmd)
    }
    #[cfg(all(target_os = "windows", not(target_os = "macos")))]
    {
        let mut cmd = tokio::process::Command::new("cmd");
        cmd.arg("/C").arg(command);
        Ok(cmd)
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "windows")))]
    {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(command);
        Ok(cmd)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = command;
        Err("voice commands are not supported on this platform".to_string())
    }
}

/// First non-empty line of `stderr`, truncated to a sane display length.
fn stderr_first_line(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            if line.chars().count() > STDERR_REPORT_LIMIT {
                let truncated: String = line.chars().take(STDERR_REPORT_LIMIT).collect();
                format!("{truncated}…")
            } else {
                line.to_string()
            }
        })
}

// ------------------------------------------------- confirmation window

/// A confirmation awaiting the user's verdict. The oneshot resolver is
/// answered by the confirm window (运行 / 取消 / Enter / Esc / timeout).
struct PendingConfirm {
    id: u64,
    responder: oneshot::Sender<bool>,
}

static PENDING_CONFIRM: Lazy<Mutex<Option<PendingConfirm>>> = Lazy::new(|| Mutex::new(None));
static NEXT_CONFIRM_ID: AtomicU64 = AtomicU64::new(1);

/// Generation counter bumped on every show/resolve; the delayed `hide()`
/// only unmaps the window if no newer show happened — same pattern as the
/// recording overlay's hide.
static CONFIRM_SHOW_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Creates the confirmation window at startup, hidden. Built eagerly (like
/// the recording overlay) so the webview and its listeners are ready long
/// before the first voice command arrives.
pub fn create_confirm_window(app_handle: &AppHandle) {
    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        CONFIRM_WINDOW_LABEL,
        WebviewUrl::App("src/voice-command-confirm/index.html".into()),
    )
    .title("Voice Command")
    .resizable(false)
    .inner_size(CONFIRM_WIDTH, CONFIRM_HEIGHT)
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    // Unlike the overlay, this window must take focus: Enter and Esc drive
    // the confirmation.
    .focusable(true)
    .focused(false)
    .visible(false);

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    if let Err(e) = builder.build() {
        debug!("Failed to create voice-command confirm window: {e}");
    }
}

/// Shows the confirmation window near the overlay position and waits for the
/// user's verdict (or the timeout). Returns whether to run the command.
async fn request_confirmation(app: &AppHandle, command: &str, source: &str) -> bool {
    let (responder, waiter) = oneshot::channel();
    let id = NEXT_CONFIRM_ID.fetch_add(1, Ordering::Relaxed);
    lock_pending().replace(PendingConfirm { id, responder });

    let handle = app.clone();
    let payload_command = command.to_string();
    let payload_source = source.to_string();
    let _ = app.run_on_main_thread(move || {
        show_confirm_on_main(&handle, id, &payload_command, &payload_source);
    });

    match tokio::time::timeout(CONFIRM_TIMEOUT, waiter).await {
        Ok(Ok(run)) => run,
        Ok(Err(_lost)) => {
            debug!("Voice-command confirmation responder dropped; treating as cancel");
            false
        }
        Err(_elapsed) => {
            info!(
                "Voice-command confirmation timed out after {}s; cancelling",
                CONFIRM_TIMEOUT.as_secs()
            );
            take_pending_confirm(id);
            false
        }
    }
}

fn lock_pending() -> std::sync::MutexGuard<'static, Option<PendingConfirm>> {
    PENDING_CONFIRM
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn take_pending_confirm(id: u64) -> Option<PendingConfirm> {
    lock_pending().take_if(|pending| pending.id == id)
}

fn show_confirm_on_main(app: &AppHandle, id: u64, command: &str, source: &str) {
    CONFIRM_SHOW_GENERATION.fetch_add(1, Ordering::SeqCst);

    let Some(window) = app.get_webview_window(CONFIRM_WINDOW_LABEL) else {
        warn!("Voice-command confirm window missing; auto-cancelling");
        if let Some(pending) = take_pending_confirm(id) {
            let _ = pending.responder.send(false);
        }
        return;
    };

    if let Some((x, y)) =
        crate::overlay::calculate_overlay_position(app, CONFIRM_WIDTH, CONFIRM_HEIGHT)
    {
        let _ = window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
    }
    let _ = window.show();
    let _ = window.set_focus();
    let _ = app.emit(
        "voice-command-confirm",
        serde_json::json!({
            "id": id,
            "command": command,
            "source": source,
            "timeout_secs": CONFIRM_TIMEOUT.as_secs(),
        }),
    );
}

/// Called by the confirm window's 运行/取消 buttons (and Enter/Esc keys).
/// Returns whether this call resolved a still-pending confirmation.
#[tauri::command]
#[specta::specta]
pub fn resolve_voice_command_confirmation(
    app: AppHandle,
    id: u64,
    run: bool,
) -> Result<bool, String> {
    let resolved = take_pending_confirm(id);
    match resolved {
        Some(pending) => {
            let _ = pending.responder.send(run);
            hide_confirm_window(&app);
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Hides the confirmation window and invalidates any scheduled result hide
/// in flight (so a result notice cannot be taken down by a stale timer).
fn hide_confirm_window(app: &AppHandle) {
    CONFIRM_SHOW_GENERATION.fetch_add(1, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window(CONFIRM_WINDOW_LABEL) {
        let _ = window.hide();
    }
}

/// Shows the result notice in the (already focused) confirm window and hides
/// it again after [`RESULT_DISPLAY_MS`]. Emitted globally so the main window
/// can toast it too.
fn show_result_notice(app: &AppHandle, result: &VoiceCommandResultEvent) {
    let handle = app.clone();
    let result = result.clone();
    let _ = app.run_on_main_thread(move || {
        CONFIRM_SHOW_GENERATION.fetch_add(1, Ordering::SeqCst);
        if let Some(window) = handle.get_webview_window(CONFIRM_WINDOW_LABEL) {
            let _ = window.show();
        }
        let _ = handle.emit("voice-command-result", &result);
        let scheduled_at = CONFIRM_SHOW_GENERATION.load(Ordering::SeqCst);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(RESULT_DISPLAY_MS));
            if CONFIRM_SHOW_GENERATION.load(Ordering::SeqCst) != scheduled_at {
                return;
            }
            if let Some(window) = handle.get_webview_window(CONFIRM_WINDOW_LABEL) {
                let _ = window.hide();
            }
        });
    });
}

/// Payload of the `voice-command-result` event.
#[derive(Clone, Debug, Serialize)]
struct VoiceCommandResultEvent {
    /// success | failed | cancelled | no_match | no_command | llm_error | spawn_error
    status: &'static str,
    command: Option<String>,
    /// "entry" or "llm"
    source: Option<&'static str>,
    exit_code: Option<i32>,
    stderr_first_line: Option<String>,
    error: Option<String>,
    latency_ms: u64,
}

// -------------------------------------------------------------- pipeline

/// Terminal outcome of one pipeline run, persisted by the caller as an
/// execution-history row.
#[derive(Clone, Debug)]
pub(crate) struct VoiceCommandRunRecord {
    /// success | failed | cancelled | no_match | no_command | llm_error | spawn_error
    pub status: &'static str,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
}

/// Shows the result notice and derives the record the caller persists.
fn finish_run(app: &AppHandle, result: VoiceCommandResultEvent) -> VoiceCommandRunRecord {
    let record = VoiceCommandRunRecord {
        status: result.status,
        command: result.command.clone(),
        exit_code: result.exit_code,
    };
    show_result_notice(app, &result);
    record
}

/// Full voice-command pipeline for one transcript: match an entry (or
/// generate a command via the LLM), optionally confirm, execute, report.
/// Returns the terminal outcome for the execution history.
pub(crate) async fn run_voice_command_pipeline(
    app: &AppHandle,
    transcript: &str,
) -> VoiceCommandRunRecord {
    let started = Instant::now();
    let settings = get_settings(app);
    let transcript = transcript.trim();
    let elapsed_ms = || started.elapsed().as_millis() as u64;

    // 1. User-defined entries first.
    let matched = match_voice_command_entry(transcript, &settings.voice_command_entries);
    let (command, source, needs_confirm) = if let Some(matched) = matched {
        let entry = matched.entry;
        let command = if entry.command.contains("$1") || entry.command.contains("$SELECTION") {
            // Parameterized entry: $1 is what was dictated after the
            // phrase, $SELECTION the text selected right now.
            let selection = if entry.command.contains("$SELECTION") {
                crate::voice_edit::read_current_selection(app)
            } else {
                None
            };
            let substituted =
                substitute_command_params(&entry.command, &matched.rest, selection.as_deref());
            info!(
                    "voice command: transcript='{}' matched entry '{}' ({}), template='{}', command='{}'",
                    crate::utils::redact_text(transcript),
                    crate::utils::redact_text(&entry.phrase),
                    if entry.skip_confirmation {
                        "no confirm"
                    } else {
                        "confirm"
                    },
                    entry.command,
                    substituted
                );
            substituted
        } else {
            info!(
                "voice command: transcript='{}' matched entry '{}' ({}), command='{}'",
                crate::utils::redact_text(transcript),
                crate::utils::redact_text(&entry.phrase),
                if entry.skip_confirmation {
                    "no confirm"
                } else {
                    "confirm"
                },
                entry.command
            );
            entry.command.clone()
        };
        (
            command,
            "entry",
            settings.voice_command_confirm && !entry.skip_confirmation,
        )
    } else if settings.voice_command_fallback_llm {
        // 2. LLM fallback. LLM-generated commands always confirm unless the
        // user turned confirmation off globally.
        match generate_command_via_llm(&settings, transcript).await {
            // "false" is the model's documented way of declining; empty is
            // the same intent with less discipline.
            Ok(command) if command.is_empty() || command.eq_ignore_ascii_case("false") => {
                warn!("voice command: the LLM returned no command");
                return finish_run(
                    app,
                    VoiceCommandResultEvent {
                        status: "no_command",
                        command: None,
                        source: Some("llm"),
                        exit_code: None,
                        stderr_first_line: None,
                        error: None,
                        latency_ms: elapsed_ms(),
                    },
                );
            }
            Ok(command) => {
                info!(
                    "voice command: transcript='{}' generated by LLM, command='{}'",
                    crate::utils::redact_text(transcript),
                    command
                );
                (command, "llm", settings.voice_command_confirm)
            }
            Err(reason) => {
                warn!("voice command: LLM generation failed: {reason}");
                return finish_run(
                    app,
                    VoiceCommandResultEvent {
                        status: "llm_error",
                        command: None,
                        source: Some("llm"),
                        exit_code: None,
                        stderr_first_line: None,
                        error: Some(reason),
                        latency_ms: elapsed_ms(),
                    },
                );
            }
        }
    } else {
        info!(
            "voice command: no entry matched transcript='{}' and the LLM fallback is off",
            crate::utils::redact_text(transcript)
        );
        return finish_run(
            app,
            VoiceCommandResultEvent {
                status: "no_match",
                command: None,
                source: None,
                exit_code: None,
                stderr_first_line: None,
                error: None,
                latency_ms: elapsed_ms(),
            },
        );
    };

    // 3. Confirmation.
    if needs_confirm && !request_confirmation(app, &command, source).await {
        info!(
            "voice command: cancelled at confirmation (command='{}')",
            command
        );
        return finish_run(
            app,
            VoiceCommandResultEvent {
                status: "cancelled",
                command: Some(command),
                source: Some(source),
                exit_code: None,
                stderr_first_line: None,
                error: None,
                latency_ms: elapsed_ms(),
            },
        );
    }

    // 4. Execute and report.
    match execute_shell_command(&command).await {
        Ok(output) => {
            let success = output.exit_code == 0;
            let stderr_line = stderr_first_line(&output.stderr);
            if success {
                info!(
                    "voice command: succeeded (exit 0) in {}ms, command='{}'",
                    elapsed_ms(),
                    command
                );
            } else {
                warn!(
                    "voice command: failed with exit {} in {}ms, command='{}', stderr: {}",
                    output.exit_code,
                    elapsed_ms(),
                    command,
                    stderr_line.as_deref().unwrap_or("(none)")
                );
            }
            finish_run(
                app,
                VoiceCommandResultEvent {
                    status: if success { "success" } else { "failed" },
                    command: Some(command),
                    source: Some(source),
                    exit_code: Some(output.exit_code),
                    stderr_first_line: stderr_line,
                    error: None,
                    latency_ms: elapsed_ms(),
                },
            )
        }
        Err(reason) => {
            error!(
                "voice command: could not execute in {}ms, command='{}': {}",
                elapsed_ms(),
                command,
                reason
            );
            finish_run(
                app,
                VoiceCommandResultEvent {
                    status: "spawn_error",
                    command: Some(command),
                    source: Some(source),
                    exit_code: None,
                    stderr_first_line: None,
                    error: Some(reason),
                    latency_ms: elapsed_ms(),
                },
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(phrase: &str, command: &str, skip_confirmation: bool) -> VoiceCommandEntry {
        VoiceCommandEntry {
            id: format!("entry-{phrase}"),
            phrase: phrase.to_string(),
            command: command.to_string(),
            skip_confirmation,
        }
    }

    #[test]
    fn exact_match_wins_over_contains() {
        let entries = vec![
            entry("打开", "echo opening", false),
            entry("打开B站", "open https://www.bilibili.com", false),
        ];
        // Whole transcript equals the second phrase; the first is only a
        // prefix of it.
        let matched = match_voice_command_entry("打开B站", &entries).unwrap();
        assert_eq!(matched.entry.command, "open https://www.bilibili.com");
        // A whole-transcript match has no leftover text for $1.
        assert_eq!(matched.rest, "");
    }

    #[test]
    fn contains_match_triggers_entry() {
        let entries = vec![entry("打开B站", "open https://www.bilibili.com", false)];
        let matched = match_voice_command_entry("帮我打开B站谢谢", &entries).unwrap();
        assert_eq!(matched.entry.command, "open https://www.bilibili.com");
    }

    #[test]
    fn pinyin_fuzzy_match_ignores_tones_and_accents() {
        let entries = vec![entry(
            "打开哔哩哔哩",
            "open https://www.bilibili.com",
            false,
        )];
        // Homophone dictation still matches: 哔→比, 哩→里.
        let matched = match_voice_command_entry("打开比哩比哩", &entries).unwrap();
        assert_eq!(matched.entry.command, "open https://www.bilibili.com");
        // zhang/zhan canonicalize to the same syllable.
        let entries = vec![entry("打开站长工具", "echo zhan", false)];
        assert!(match_voice_command_entry("打开站长工具", &entries).is_some());
    }

    #[test]
    fn latin_phrases_match_case_insensitively() {
        let entries = vec![entry("open terminal", "open -a Terminal", false)];
        assert!(match_voice_command_entry("please OPEN Terminal now", &entries).is_some());
    }

    #[test]
    fn no_match_returns_none() {
        let entries = vec![entry("打开B站", "open https://www.bilibili.com", false)];
        assert!(match_voice_command_entry("今天天气怎么样", &entries).is_none());
        assert!(match_voice_command_entry("", &entries).is_none());
        assert!(match_voice_command_entry("   ", &entries).is_none());
    }

    #[test]
    fn empty_phrase_never_matches() {
        let entries = vec![entry("  ", "echo hi", false)];
        assert!(match_voice_command_entry("anything", &entries).is_none());
    }

    #[test]
    fn first_entry_wins_within_the_same_class() {
        let entries = vec![
            entry("打开B站", "echo first", false),
            entry("打开B站", "echo second", false),
        ];
        let matched = match_voice_command_entry("打开B站", &entries).unwrap();
        assert_eq!(matched.entry.command, "echo first");
    }

    #[test]
    fn rest_parameter_is_the_text_after_the_phrase() {
        let entries = vec![entry("搜索", "open \"https://x.com/?q=$1\"", false)];
        // $1 is everything dictated after the phrase, verbatim.
        let matched = match_voice_command_entry("帮我搜索深度学习教程", &entries).unwrap();
        assert_eq!(matched.rest, "深度学习教程");

        // Rest maps back through the original text, not the pinyin tokens.
        let entries = vec![entry("比哩比哩", "echo $1", false)];
        let matched = match_voice_command_entry("打开哔哩哔哩首页", &entries).unwrap();
        assert_eq!(matched.rest, "首页");
    }

    #[test]
    fn exact_match_has_empty_rest() {
        let entries = vec![entry("打开B站", "open https://www.bilibili.com", false)];
        let matched = match_voice_command_entry("打开B站", &entries).unwrap();
        assert_eq!(matched.rest, "");
    }

    #[test]
    fn params_substitute_verbatim() {
        assert_eq!(
            substitute_command_params("open \"?q=$1\"", "深度学习", None),
            "open \"?q=深度学习\""
        );
        assert_eq!(
            substitute_command_params("echo $SELECTION", "", None),
            "echo "
        );
        assert_eq!(
            substitute_command_params("echo $SELECTION", "unused", Some("选中的文字")),
            "echo 选中的文字"
        );
        // Both parameters in one command.
        assert_eq!(
            substitute_command_params("announce $1 about $SELECTION", "完成", Some("报告")),
            "announce 完成 about 报告"
        );
        // Commands without placeholders pass through untouched.
        assert_eq!(
            substitute_command_params("open -a Safari", "ignored", None),
            "open -a Safari"
        );
    }

    #[test]
    fn code_fences_are_stripped() {
        assert_eq!(
            strip_code_fences("```zsh\nopen https://x.com\n```"),
            "open https://x.com"
        );
        assert_eq!(
            strip_code_fences("```\nopen -a Safari\n```"),
            "open -a Safari"
        );
        assert_eq!(strip_code_fences("open -a Safari"), "open -a Safari");
        // No trailing fence: the leading fence line is still dropped.
        assert_eq!(strip_code_fences("```bash\necho hi\n"), "echo hi");
    }

    #[test]
    fn extract_command_takes_the_first_non_empty_line() {
        assert_eq!(
            extract_command("open https://www.bilibili.com"),
            "open https://www.bilibili.com"
        );
        assert_eq!(
            extract_command("\n<think>reasoning</think>\n```zsh\nopen -a Safari\n```\n"),
            "open -a Safari"
        );
        assert_eq!(extract_command("   \n\n"), "");
    }

    #[test]
    fn stderr_first_line_takes_first_non_empty_trimmed_line() {
        assert_eq!(
            stderr_first_line("\n  zsh: command not found: foo\nsecond line"),
            Some("zsh: command not found: foo".to_string())
        );
        assert_eq!(stderr_first_line(""), None);
        assert_eq!(stderr_first_line(" \n "), None);
    }

    #[tokio::test]
    async fn shell_command_runs_and_reports_exit_code_and_stderr() {
        // Picked to work in sh/zsh alike.
        let output = execute_shell_command("echo oops >&2; exit 3")
            .await
            .unwrap();
        assert_eq!(output.exit_code, 3);
        assert_eq!(stderr_first_line(&output.stderr).as_deref(), Some("oops"));

        let output = execute_shell_command("true").await.unwrap();
        assert_eq!(output.exit_code, 0);
        assert!(stderr_first_line(&output.stderr).is_none());
    }

    #[tokio::test]
    async fn shell_command_times_out() {
        let started = Instant::now();
        let result = execute_shell_command("sleep 60").await;
        let error = result.unwrap_err();
        assert!(error.contains("timed out"), "unexpected error: {error}");
        // Killed around the 30s cap, not after the full sleep.
        assert!(started.elapsed() < Duration::from_secs(45));
    }
}
