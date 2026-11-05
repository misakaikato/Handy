//! Voice notes: a dedicated shortcut (binding id `voice_note`, off by default
//! behind `voice_note_enabled`) appends what was said to today's daily note in
//! an Obsidian vault. It only needs the vault folder and its daily-note config,
//! so Obsidian itself doesn't have to be running.
//!
//! The note is the user's, and Obsidian or a sync plugin may be writing to it at
//! the same time. So this module appends whenever it can, replaces the file only
//! when the entry belongs in the middle and the file hasn't changed since it was
//! read, and never writes outside the vault.

use chrono::NaiveDateTime;
use log::warn;
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;
use tauri::{AppHandle, Manager};

const DEFAULT_DATE_FORMAT: &str = "YYYY-MM-DD";
const DEFAULT_TIME_FORMAT: &str = "HH:mm";
const TASK_PREFIX: &str = "待办";
const CONTINUATION_INDENT: &str = "    ";
const SECTION_LEVEL: usize = 3;
/// How many times a replace is recomputed when the file keeps changing under it.
const REPLACE_ATTEMPTS: usize = 3;

/// Serializes this process's writes, so two notes can't overwrite each other.
static NOTE_WRITE_LOCK: Mutex<()> = Mutex::new(());

// ----------------------------------------------------------- daily-note config

#[derive(Debug, PartialEq, Eq)]
struct DailyNoteConfig {
    folder: String,
    format: String,
    template: Option<String>,
}

impl Default for DailyNoteConfig {
    fn default() -> Self {
        Self {
            folder: String::new(),
            format: DEFAULT_DATE_FORMAT.to_string(),
            template: None,
        }
    }
}

/// A string field of the config: `None` when absent, null or blank. Any other
/// type means the file isn't what it claims to be.
fn config_field(config: &Map<String, Value>, name: &str) -> Result<Option<String>, String> {
    match config.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            Ok((!value.is_empty()).then(|| value.to_string()))
        }
        Some(_) => Err(format!("daily-notes.json: '{name}' is not a string")),
    }
}

/// Reads `<vault>/.obsidian/daily-notes.json`. A vault without one uses
/// Obsidian's defaults; a file that can't be read is an error, not a default.
fn read_daily_config(vault: &Path) -> Result<DailyNoteConfig, String> {
    let path = vault.join(".obsidian").join("daily-notes.json");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(DailyNoteConfig::default()),
        Err(e) => return Err(format!("Can't read {}: {e}", path.display())),
    };
    let config: Map<String, Value> = serde_json::from_str(&content)
        .map_err(|e| format!("Can't parse {}: {e}", path.display()))?;
    let defaults = DailyNoteConfig::default();
    Ok(DailyNoteConfig {
        folder: config_field(&config, "folder")?.unwrap_or(defaults.folder),
        format: config_field(&config, "format")?.unwrap_or(defaults.format),
        template: config_field(&config, "template")?,
    })
}

// ------------------------------------------------------------ moment-style dates

fn chrono_specifier(token: &str) -> Option<&'static str> {
    Some(match token {
        "YYYY" => "%Y",
        "YY" => "%y",
        "MM" => "%m",
        "M" => "%-m",
        "DD" => "%d",
        "D" => "%-d",
        "HH" => "%H",
        "mm" => "%M",
        "ss" => "%S",
        "ddd" => "%a",
        "dddd" => "%A",
        _ => return None,
    })
}

/// Formats `at` with the subset of moment.js tokens listed in
/// [`chrono_specifier`], plus `[literal]`. Anything else is an error: a guess
/// here would name the wrong file.
fn format_moment(format: &str, at: &NaiveDateTime) -> Result<String, String> {
    let mut out = String::with_capacity(format.len());
    let mut rest = format;
    while let Some(first) = rest.chars().next() {
        if first == '[' {
            let end = rest
                .find(']')
                .ok_or_else(|| format!("Unclosed '[' in date format '{format}'"))?;
            out.push_str(&rest[1..end]);
            rest = &rest[end + 1..];
        } else if first.is_ascii_alphabetic() {
            let end = rest.find(|c| c != first).unwrap_or(rest.len());
            let (token, tail) = rest.split_at(end);
            let specifier = chrono_specifier(token)
                .ok_or_else(|| format!("Unsupported token '{token}' in date format '{format}'"))?;
            out.push_str(&at.format(specifier).to_string());
            rest = tail;
        } else if first == '\\' {
            return Err(format!("Unsupported '\\' in date format '{format}'"));
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ note paths

/// Rejects anything that could leave the vault once joined to it: `..` and
/// absolute paths. Backslashes count as separators on every platform, because a
/// synced vault's config may have been written on Windows.
fn ensure_vault_relative(relative: &str) -> Result<(), String> {
    let escapes = relative.split(['/', '\\']).any(|part| part == "..")
        || Path::new(relative)
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir));
    if escapes {
        return Err(format!("'{relative}' points outside the vault"));
    }
    Ok(())
}

/// `<vault>/<folder>/<formatted date>.md`, always inside the vault.
fn daily_note_path(
    vault: &Path,
    config: &DailyNoteConfig,
    at: &NaiveDateTime,
) -> Result<PathBuf, String> {
    ensure_vault_relative(&config.folder)?;
    let name = format_moment(&config.format, at)?;
    ensure_vault_relative(&name)?;
    if name.ends_with(['/', '\\']) || name.is_empty() {
        return Err(format!(
            "Date format '{}' doesn't produce a file name",
            config.format
        ));
    }
    Ok(vault.join(&config.folder).join(format!("{name}.md")))
}

// ------------------------------------------------------------------- templates

fn render_placeholder(placeholder: &str, at: &NaiveDateTime, title: &str) -> Option<String> {
    let (name, format) = match placeholder.split_once(':') {
        Some((name, format)) => (name.trim(), Some(format.trim())),
        None => (placeholder.trim(), None),
    };
    let default_format = match name.to_ascii_lowercase().as_str() {
        "title" if format.is_none() => return Some(title.to_string()),
        "date" => DEFAULT_DATE_FORMAT,
        "time" => DEFAULT_TIME_FORMAT,
        _ => return None,
    };
    format_moment(format.unwrap_or(default_format), at)
        .map_err(|e| warn!("Leaving a template placeholder as is: {e}"))
        .ok()
}

/// Replaces `{{date}}`, `{{time}}`, `{{title}}`, `{{date:FORMAT}}` and
/// `{{time:FORMAT}}`. Anything else in braces is left for the user to see.
fn render_template(template: &str, at: &NaiveDateTime, title: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        let inner = &rest[open + 2..];
        let Some(close) = inner.find("}}") else {
            break;
        };
        let after = close + 2;
        out.push_str(&rest[..open]);
        match render_placeholder(&inner[..close], at, title) {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[open..open + 2 + after]),
        }
        rest = &inner[after..];
    }
    out.push_str(rest);
    out
}

// --------------------------------------------------------------------- entries

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoteKind {
    Note,
    Task,
}

fn is_task_separator(c: char) -> bool {
    matches!(c, '：' | ':' | '，' | ',' | '、') || c.is_whitespace()
}

/// `待办` followed by a separator makes the rest a task. `待办事项很多` is just a
/// sentence, and a bare `待办` has nothing to track, so both stay plain notes.
fn classify(text: &str) -> (NoteKind, &str) {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix(TASK_PREFIX) {
        let body = rest.trim_start_matches(is_task_separator);
        if body.len() < rest.len() && !body.is_empty() {
            return (NoteKind::Task, body);
        }
    }
    (NoteKind::Note, text)
}

/// One list item: `- HH:MM text`, or `- [ ] text` for a task, which carries no
/// time so it stays clean in Tasks queries. Later lines become its children, and
/// the indent keeps them from reading as headings or code fences.
fn format_entry(kind: NoteKind, text: &str, at: &NaiveDateTime) -> String {
    let mut entry = match kind {
        NoteKind::Note => format!("- {} ", at.format("%H:%M")),
        NoteKind::Task => "- [ ] ".to_string(),
    };
    let mut lines = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty());
    if let Some(first) = lines.next() {
        entry.push_str(first.trim_start());
    }
    for line in lines {
        entry.push('\n');
        entry.push_str(CONTINUATION_INDENT);
        entry.push_str(line);
    }
    entry
}

// ------------------------------------------------------------- markdown scanning

fn leading_spaces(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// Tracks fenced code blocks, line by line.
#[derive(Default)]
struct FenceTracker {
    open: Option<(char, usize)>,
}

impl FenceTracker {
    /// Whether `line` is code: a fence line, or anything between two of them.
    fn is_code(&mut self, line: &str) -> bool {
        let line = line.trim_end();
        let indent = leading_spaces(line);
        let body = &line[indent..];
        let fence_char = body.chars().next().filter(|c| matches!(c, '`' | '~'));
        let run = fence_char.map_or(0, |c| body.len() - body.trim_start_matches(c).len());
        match (self.open, fence_char) {
            (Some((open_char, open_run)), Some(c))
                if c == open_char && run >= open_run && indent <= 3 && run == body.len() =>
            {
                self.open = None;
                true
            }
            (Some(_), _) => true,
            // An info string can't hold a backtick: "```x```" is inline code.
            (None, Some(c))
                if run >= 3 && indent <= 3 && (c == '~' || !body[run..].contains('`')) =>
            {
                self.open = Some((c, run));
                true
            }
            (None, _) => false,
        }
    }
}

/// The level and title of an ATX heading.
fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let line = line.trim_end();
    let indent = leading_spaces(line);
    if indent > 3 {
        return None;
    }
    let body = &line[indent..];
    let level = body.len() - body.trim_start_matches('#').len();
    let rest = &body[level..];
    if !(1..=6).contains(&level) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let title = rest.trim();
    // A closing run of #s only counts after a space: "C#" keeps its #.
    let without_closing = title.trim_end_matches('#');
    let title = if without_closing.ends_with([' ', '\t']) || without_closing.is_empty() {
        without_closing.trim_end()
    } else {
        title
    };
    Some((level, title))
}

// ------------------------------------------------------------------ insert plans

#[derive(Debug, PartialEq, Eq)]
enum Insert {
    /// Add this at the end of the file.
    Append(String),
    /// The whole file with the entry in place.
    Rewrite(String),
}

/// What to append for a section the file doesn't have yet.
fn new_section_block(content: &str, section: &str, entry: &str) -> String {
    let separator = if content.is_empty() || content.ends_with("\n\n") {
        ""
    } else if content.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{separator}### {section}\n{entry}\n")
}

/// Decides how `entry` joins the section: at the end of the file when that's
/// where the section ends, otherwise after its last line of content.
fn plan_insert(content: &str, section: &str, entry: &str) -> Insert {
    let mut fences = FenceTracker::default();
    // The end of the section's last non-blank line, once inside the section.
    let mut section_end = None;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let line_end = offset + line.len();
        let heading = if fences.is_code(line) {
            None
        } else {
            parse_heading(line)
        };
        match (section_end, heading) {
            (Some(end), Some((level, _))) if level <= SECTION_LEVEL => {
                let (before, after) = content.split_at(end);
                return Insert::Rewrite(format!("{before}{entry}\n{after}"));
            }
            (None, Some((SECTION_LEVEL, title))) if title == section => {
                section_end = Some(line_end);
            }
            (Some(_), _) if !line.trim().is_empty() => section_end = Some(line_end),
            _ => {}
        }
        offset = line_end;
    }
    Insert::Append(match section_end {
        None => new_section_block(content, section, entry),
        Some(_) if content.ends_with('\n') => format!("{entry}\n"),
        Some(_) => format!("\n{entry}\n"),
    })
}

// ----------------------------------------------------------------- writing notes

/// Modification time and length: what says a file changed since it was read.
fn file_stamp(path: &Path) -> Result<(SystemTime, u64), String> {
    let metadata = fs::metadata(path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    let modified = metadata
        .modified()
        .map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    Ok((modified, metadata.len()))
}

fn read_note(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("Can't read {}: {e}", path.display()))?;
    String::from_utf8(bytes)
        .map_err(|_| format!("{} isn't UTF-8, so it was left alone", path.display()))
}

fn append_text(path: &Path, text: &str) -> Result<(), String> {
    OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| format!("Can't write to {}: {e}", path.display()))
}

/// Replaces `path` with `content` through a temporary file beside it, unless the
/// file no longer matches `stamp`. Returns whether it replaced the file.
fn replace_if_unchanged(
    path: &Path,
    content: &str,
    stamp: (SystemTime, u64),
    before_commit: &mut impl FnMut(),
) -> Result<bool, String> {
    let permissions = fs::metadata(path)
        .map_err(|e| format!("Can't read {}: {e}", path.display()))?
        .permissions();
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    // Hidden, so Obsidian doesn't index it. Writes are serialized and the app
    // runs once, so reusing the name can only replace a leftover from a crash.
    let temp = path.with_file_name(format!(".{file_name}.handy-tmp"));
    let write_temp = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.set_permissions(permissions)?;
        // The rename must never expose a file whose content isn't on disk yet.
        file.sync_all()
    };
    let result = write_temp()
        .map_err(|e| format!("Can't write {}: {e}", temp.display()))
        .and_then(|()| {
            before_commit();
            if file_stamp(path)? != stamp {
                return Ok(false);
            }
            fs::rename(&temp, path)
                .map(|()| true)
                .map_err(|e| format!("Can't replace {}: {e}", path.display()))
        });
    if !matches!(result, Ok(true)) {
        if let Err(e) = fs::remove_file(&temp) {
            warn!("Couldn't remove {}: {e}", temp.display());
        }
    }
    result
}

/// Adds `entry` to the note at `path`. A replace that keeps losing to outside
/// edits ends up at the end of the file under its own heading: a note slightly
/// out of place beats overwriting the user's changes. `before_commit` runs
/// between preparing a replace and checking the file one last time.
fn insert_entry(
    path: &Path,
    section: &str,
    entry: &str,
    mut before_commit: impl FnMut(),
) -> Result<(), String> {
    for _ in 0..REPLACE_ATTEMPTS {
        let stamp = file_stamp(path)?;
        let content = read_note(path)?;
        match plan_insert(&content, section, entry) {
            Insert::Append(addition) => return append_text(path, &addition),
            // A rename would turn a linked note into a separate copy.
            Insert::Rewrite(_) if path.is_symlink() => break,
            Insert::Rewrite(updated) => {
                if replace_if_unchanged(path, &updated, stamp, &mut before_commit)? {
                    return Ok(());
                }
            }
        }
    }
    warn!(
        "Appending to the end of {}: it can't be safely replaced",
        path.display()
    );
    let content = read_note(path)?;
    append_text(path, &new_section_block(&content, section, entry))
}

/// The new note's text: its template rendered, or nothing if the template is
/// missing.
fn new_note_content(
    vault: &Path,
    config: &DailyNoteConfig,
    path: &Path,
    at: &NaiveDateTime,
) -> Result<String, String> {
    let Some(template) = &config.template else {
        return Ok(String::new());
    };
    ensure_vault_relative(template)?;
    let template_path = vault.join(format!("{template}.md"));
    let template = match fs::read_to_string(&template_path) {
        Ok(template) => template,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            warn!(
                "Daily note template {} is missing; starting an empty note",
                template_path.display()
            );
            return Ok(String::new());
        }
        Err(e) => return Err(format!("Can't read {}: {e}", template_path.display())),
    };
    let title = path.file_stem().unwrap_or_default().to_string_lossy();
    Ok(render_template(&template, at, &title))
}

/// Creates the note if it doesn't exist. If Obsidian gets there first, its file
/// stands.
fn ensure_note_exists(
    vault: &Path,
    config: &DailyNoteConfig,
    path: &Path,
    at: &NaiveDateTime,
) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Can't create {}: {e}", parent.display()))?;
    }
    let content = new_note_content(vault, config, path, at)?;
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file
            .write_all(content.as_bytes())
            .map_err(|e| format!("Can't write to {}: {e}", path.display())),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(format!("Can't create {}: {e}", path.display())),
    }
}

/// Appends `text` under `### <section>` in the daily note for `at`, and returns
/// the note's path. A missing vault is an error rather than something to create:
/// a mistyped path must not quietly start a new vault.
pub fn append_to_daily_note(
    vault: &Path,
    section: &str,
    text: &str,
    at: NaiveDateTime,
) -> Result<PathBuf, String> {
    let _serialized = NOTE_WRITE_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !vault.is_absolute() || !vault.is_dir() {
        return Err(format!("Vault folder not found: {}", vault.display()));
    }
    let config = read_daily_config(vault)?;
    let path = daily_note_path(vault, &config, &at)?;
    ensure_note_exists(vault, &config, &path, &at)?;
    let (kind, body) = classify(text);
    insert_entry(&path, section.trim(), &format_entry(kind, body, &at), || {})?;
    Ok(path)
}

// --------------------------------------------------------------- settings support

/// The vault setting as a path. A note can't start without one.
pub fn configured_vault(setting: Option<&str>) -> Result<PathBuf, String> {
    setting
        .map(str::trim)
        .filter(|vault| !vault.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "No vault selected. Choose one in Settings > Advanced.".to_string())
}

/// The paths in Obsidian's `obsidian.json`, the open vault first.
fn registered_vaults(registry: &str) -> Vec<String> {
    let Ok(registry) = serde_json::from_str::<Value>(registry) else {
        return Vec::new();
    };
    let Some(vaults) = registry.get("vaults").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut found: Vec<(bool, String)> = vaults
        .values()
        .filter_map(|vault| {
            let path = vault.get("path")?.as_str()?.to_string();
            let open = vault.get("open").and_then(Value::as_bool).unwrap_or(false);
            Some((open, path))
        })
        .collect();
    found.sort_by_key(|(open, _)| !open);
    found.into_iter().map(|(_, path)| path).collect()
}

/// The vaults Obsidian knows about, the open one first. Empty if it can't tell.
#[tauri::command]
#[specta::specta]
pub fn detect_obsidian_vaults(app: AppHandle) -> Vec<String> {
    let Ok(config_dir) = app.path().config_dir() else {
        return Vec::new();
    };
    fs::read_to_string(config_dir.join("obsidian").join("obsidian.json"))
        .map(|registry| registered_vaults(&registry))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::cell::Cell;
    use tempfile::TempDir;

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 5)
            .unwrap()
            .and_hms_opt(hour, minute, 9)
            .unwrap()
    }

    fn config(folder: &str, format: &str) -> DailyNoteConfig {
        DailyNoteConfig {
            folder: folder.to_string(),
            format: format.to_string(),
            template: None,
        }
    }

    // --- config and paths

    #[test]
    fn the_real_config_names_the_nested_daily_note() {
        let path = daily_note_path(
            Path::new("/vault"),
            &config("02-起居注", "YYYY/MM/YYYY-MM-DD"),
            &at(9, 30),
        )
        .unwrap();
        assert_eq!(path, Path::new("/vault/02-起居注/2026/11/2026-11-05.md"));
    }

    #[test]
    fn a_vault_without_daily_note_config_uses_the_defaults() {
        let vault = TempDir::new().unwrap();
        let config = read_daily_config(vault.path()).unwrap();
        assert_eq!(config, DailyNoteConfig::default());
        assert_eq!(
            daily_note_path(vault.path(), &config, &at(9, 30)).unwrap(),
            vault.path().join("2026-11-05.md")
        );
    }

    fn write_daily_config(vault: &Path, content: &[u8]) {
        fs::create_dir_all(vault.join(".obsidian")).unwrap();
        fs::write(vault.join(".obsidian/daily-notes.json"), content).unwrap();
    }

    #[test]
    fn daily_note_config_is_read_with_blank_fields_as_defaults() {
        let vault = TempDir::new().unwrap();
        write_daily_config(
            vault.path(),
            r#"{"template": "模板/日记", "folder": "日记", "format": ""}"#.as_bytes(),
        );
        assert_eq!(
            read_daily_config(vault.path()).unwrap(),
            DailyNoteConfig {
                folder: "日记".to_string(),
                format: DEFAULT_DATE_FORMAT.to_string(),
                template: Some("模板/日记".to_string()),
            }
        );
    }

    #[test]
    fn a_broken_daily_note_config_is_an_error() {
        for broken in [&b"{not json"[..], b"[]", br#"{"folder": 3}"#, b"\xff\xfe"] {
            let vault = TempDir::new().unwrap();
            write_daily_config(vault.path(), broken);
            assert!(read_daily_config(vault.path()).is_err(), "{broken:?}");
        }
    }

    #[test]
    fn format_moment_supports_the_listed_tokens() {
        let cases = [
            ("YYYY-MM-DD", "2026-11-05"),
            ("YY/M/D", "26/11/5"),
            ("HH:mm:ss", "09:30:09"),
            ("ddd dddd", "Thu Thursday"),
            ("YYYY年MM月DD日", "2026年11月05日"),
            ("YYYYMMDD", "20261105"),
        ];
        for (format, expected) in cases {
            assert_eq!(format_moment(format, &at(9, 30)).unwrap(), expected);
        }
    }

    #[test]
    fn format_moment_keeps_bracketed_literals() {
        assert_eq!(
            format_moment("[YYYY Q 字面量]-YYYY", &at(9, 30)).unwrap(),
            "YYYY Q 字面量-2026"
        );
    }

    #[test]
    fn format_moment_rejects_anything_else() {
        for format in [
            "Q", "YYYY-Q", "YYY", "YYYYY", "MMM", "Do", "dd", "H", "m", "T", "[open", "\\Y",
        ] {
            assert!(format_moment(format, &at(9, 30)).is_err(), "{format}");
        }
    }

    #[test]
    fn daily_note_path_refuses_to_leave_the_vault() {
        let vault = Path::new("/vault");
        for (folder, format) in [
            ("..", "YYYY"),
            ("a/../..", "YYYY"),
            ("a\\..\\..", "YYYY"),
            ("/etc", "YYYY"),
            ("", "../YYYY"),
            ("", "[..]/YYYY"),
            ("", "[/etc/]YYYY"),
            ("", "a\\..\\YYYY"),
        ] {
            assert!(
                daily_note_path(vault, &config(folder, format), &at(9, 30)).is_err(),
                "{folder} {format}"
            );
        }
    }

    #[test]
    fn daily_note_path_needs_a_file_name() {
        let vault = Path::new("/vault");
        assert!(daily_note_path(vault, &config("", "YYYY/"), &at(9, 30)).is_err());
        assert!(daily_note_path(vault, &config("", "[]"), &at(9, 30)).is_err());
    }

    // --- templates

    #[test]
    fn a_template_without_placeholders_is_unchanged() {
        let template = "### 任务\n```tasks\nnot done\n```\n{ {not one} }\n{{unclosed";
        assert_eq!(render_template(template, &at(9, 30), "t"), template);
    }

    #[test]
    fn template_placeholders_are_replaced() {
        assert_eq!(
            render_template(
                "{{title}} {{date}} {{time}} {{date:YYYY}} {{time:HH}} {{DATE:[y]YY}}",
                &at(9, 30),
                "2026-11-05"
            ),
            "2026-11-05 2026-11-05 09:30 2026 09 y26"
        );
    }

    #[test]
    fn unknown_template_placeholders_stay_visible() {
        let template = "{{date:Q}} {{tasks}} {{title:x}} {{date}}";
        assert_eq!(
            render_template(template, &at(9, 30), "t"),
            "{{date:Q}} {{tasks}} {{title:x}} 2026-11-05"
        );
    }

    // --- entries

    #[test]
    fn classify_spots_the_task_prefix() {
        for text in [
            "待办：买牛奶",
            "待办 买牛奶",
            "待办,买牛奶",
            "  待办、 买牛奶 ",
        ] {
            assert_eq!(classify(text), (NoteKind::Task, "买牛奶"), "{text}");
        }
    }

    #[test]
    fn classify_leaves_everything_else_a_note() {
        assert_eq!(classify("待办事项很多"), (NoteKind::Note, "待办事项很多"));
        assert_eq!(classify("待办"), (NoteKind::Note, "待办"));
        assert_eq!(classify("待办："), (NoteKind::Note, "待办："));
        assert_eq!(classify(" 今天要买牛奶 "), (NoteKind::Note, "今天要买牛奶"));
    }

    #[test]
    fn format_entry_stamps_a_note_with_the_time() {
        assert_eq!(
            format_entry(NoteKind::Note, "买牛奶", &at(9, 5)),
            "- 09:05 买牛奶"
        );
    }

    #[test]
    fn format_entry_leaves_the_time_off_a_task() {
        assert_eq!(
            format_entry(NoteKind::Task, "买牛奶", &at(9, 5)),
            "- [ ] 买牛奶"
        );
    }

    #[test]
    fn format_entry_indents_later_lines_and_skips_blank_ones() {
        assert_eq!(
            format_entry(NoteKind::Note, "第一\n\n- 第二\r\n  \n  - 第三", &at(9, 5)),
            "- 09:05 第一\n    - 第二\n      - 第三"
        );
        assert_eq!(
            format_entry(NoteKind::Task, "第一\n第二", &at(9, 5)),
            "- [ ] 第一\n    第二"
        );
    }

    // --- insert plans

    fn append(text: &str) -> Insert {
        Insert::Append(text.to_string())
    }

    fn rewrite(text: &str) -> Insert {
        Insert::Rewrite(text.to_string())
    }

    #[test]
    fn plan_starts_the_section_when_the_file_has_none() {
        assert_eq!(
            plan_insert("# 标题\n正文\n", "随手记", "- x"),
            append("\n### 随手记\n- x\n")
        );
        assert_eq!(
            plan_insert("正文\n\n", "随手记", "- x"),
            append("### 随手记\n- x\n")
        );
        assert_eq!(
            plan_insert("", "随手记", "- x"),
            append("### 随手记\n- x\n")
        );
    }

    #[test]
    fn plan_appends_when_the_section_ends_the_file() {
        assert_eq!(
            plan_insert("# 标题\n### 随手记\n- a\n", "随手记", "- x"),
            append("- x\n")
        );
        assert_eq!(
            plan_insert("### 随手记\n", "随手记", "- x"),
            append("- x\n")
        );
    }

    #[test]
    fn plan_appends_when_only_lower_headings_follow_the_section() {
        assert_eq!(
            plan_insert("### 随手记\n- a\n#### 细节\n正文\n", "随手记", "- x"),
            append("- x\n")
        );
    }

    #[test]
    fn plan_rewrites_when_a_same_level_heading_follows_the_section() {
        assert_eq!(
            plan_insert("### 随手记\n- a\n\n\n### 其他\n正文\n", "随手记", "- x"),
            rewrite("### 随手记\n- a\n- x\n\n\n### 其他\n正文\n")
        );
    }

    #[test]
    fn plan_rewrites_when_a_higher_heading_follows_the_section() {
        assert_eq!(
            plan_insert("### 随手记\n\n# 其他", "随手记", "- x"),
            rewrite("### 随手记\n- x\n\n# 其他")
        );
    }

    #[test]
    fn plan_ignores_headings_inside_code_blocks() {
        let fake_section = "```\n### 随手记\n```\n~~~md\n### 随手记\n~~~\n";
        assert_eq!(
            plan_insert(fake_section, "随手记", "- x"),
            append("\n### 随手记\n- x\n")
        );

        let fake_next = "### 随手记\n- a\n```\n### 其他\n```\n";
        assert_eq!(plan_insert(fake_next, "随手记", "- x"), append("- x\n"));
    }

    #[test]
    fn plan_only_closes_a_fence_with_a_matching_one() {
        let content = "````\n```\n### 随手记\n~~~\n````\n### 随手记\n";
        assert_eq!(plan_insert(content, "随手记", "- x"), append("- x\n"));
        // Inline code on one line opens nothing.
        let inline = "```a```\n### 随手记\n";
        assert_eq!(plan_insert(inline, "随手记", "- x"), append("- x\n"));
    }

    #[test]
    fn plan_adds_the_missing_final_newline() {
        assert_eq!(
            plan_insert("### 随手记\n- a", "随手记", "- x"),
            append("\n- x\n")
        );
        assert_eq!(
            plan_insert("正文", "随手记", "- x"),
            append("\n\n### 随手记\n- x\n")
        );
    }

    #[test]
    fn plan_matches_only_the_exact_section_heading() {
        for other in [
            "## 随手记\n",
            "#### 随手记\n",
            "    ### 随手记\n",
            "###随手记\n",
        ] {
            assert_eq!(
                plan_insert(other, "随手记", "- x"),
                append("\n### 随手记\n- x\n"),
                "{other}"
            );
        }
        for same in ["### 随手记 \n", "  ### 随手记\n", "### 随手记 ###\n"] {
            assert_eq!(
                plan_insert(same, "随手记", "- x"),
                append("- x\n"),
                "{same}"
            );
        }
    }

    #[test]
    fn plan_keeps_a_later_note_after_the_rendered_entry() {
        // Later lines of an entry are indented, so they can't end the section.
        let entry = format_entry(NoteKind::Note, "第一\n### 假标题\n```", &at(9, 5));
        let content = format!("### 随手记\n{entry}\n");
        assert_eq!(plan_insert(&content, "随手记", "- y"), append("- y\n"));
    }

    // --- writing to disk

    const TEMPLATE: &str = "### 任务\n```tasks\nnot done\n```\n";

    fn vault_with_template() -> TempDir {
        let vault = TempDir::new().unwrap();
        write_daily_config(
            vault.path(),
            r#"{"template": "模板/日记", "folder": "日记", "format": "YYYY/MM/YYYY-MM-DD"}"#
                .as_bytes(),
        );
        fs::create_dir_all(vault.path().join("模板")).unwrap();
        fs::write(vault.path().join("模板/日记.md"), TEMPLATE).unwrap();
        vault
    }

    /// Everything in `dir` except `.obsidian`, to spot files left behind.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != ".obsidian")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_missing_note_is_created_from_its_template() {
        let vault = vault_with_template();
        let path = append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).unwrap();
        assert_eq!(path, vault.path().join("日记/2026/11/2026-11-05.md"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{TEMPLATE}\n### 随手记\n- 09:05 想法\n")
        );
    }

    #[test]
    fn a_task_lands_as_a_checkbox_under_the_section() {
        let vault = vault_with_template();
        let path = append_to_daily_note(vault.path(), "随手记", "待办 打电话", at(9, 5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{TEMPLATE}\n### 随手记\n- [ ] 打电话\n")
        );
    }

    #[test]
    fn a_missing_template_starts_an_empty_note() {
        let vault = vault_with_template();
        fs::remove_file(vault.path().join("模板/日记.md")).unwrap();
        let path = append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "### 随手记\n- 09:05 想法\n"
        );
    }

    #[test]
    fn a_template_outside_the_vault_is_refused() {
        let vault = TempDir::new().unwrap();
        write_daily_config(vault.path(), br#"{"template": "../secret"}"#);
        assert!(append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).is_err());
        assert!(entries(vault.path()).is_empty());
    }

    #[test]
    fn writes_arrive_in_order_under_one_section() {
        let vault = vault_with_template();
        append_to_daily_note(vault.path(), "随手记", "第一", at(9, 5)).unwrap();
        let path = append_to_daily_note(vault.path(), "随手记", "第二", at(9, 6)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{TEMPLATE}\n### 随手记\n- 09:05 第一\n- 09:06 第二\n")
        );
    }

    #[test]
    fn a_missing_vault_is_an_error_and_is_not_created() {
        let parent = TempDir::new().unwrap();
        let vault = parent.path().join("不存在");
        assert!(append_to_daily_note(&vault, "随手记", "想法", at(9, 5)).is_err());
        assert!(!vault.exists());
    }

    #[test]
    fn a_relative_vault_is_an_error() {
        assert!(append_to_daily_note(Path::new("."), "随手记", "想法", at(9, 5)).is_err());
    }

    #[test]
    fn a_broken_config_writes_nothing() {
        let vault = TempDir::new().unwrap();
        write_daily_config(vault.path(), b"{not json");
        assert!(append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).is_err());
        assert!(entries(vault.path()).is_empty());
    }

    #[test]
    fn a_folder_outside_the_vault_writes_nothing() {
        let parent = TempDir::new().unwrap();
        let vault = parent.path().join("库");
        fs::create_dir(&vault).unwrap();
        write_daily_config(&vault, br#"{"folder": "../outside"}"#);
        assert!(append_to_daily_note(&vault, "随手记", "想法", at(9, 5)).is_err());
        assert_eq!(entries(parent.path()), ["库"]);
        assert!(entries(&vault).is_empty());
    }

    #[test]
    fn existing_content_survives_byte_for_byte() {
        let vault = TempDir::new().unwrap();
        // CRLF, trailing spaces, no final newline: none of it is ours to tidy.
        let original = "# 标题  \r\n\r\n正文\t尾巴 ";
        let path = vault.path().join("2026-11-05.md");
        fs::write(&path, original).unwrap();
        append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{original}\n\n### 随手记\n- 09:05 想法\n")
        );
    }

    #[test]
    fn a_mid_file_section_is_rewritten_keeping_the_rest() {
        let vault = TempDir::new().unwrap();
        let path = vault.path().join("2026-11-05.md");
        fs::write(&path, "前言\n### 随手记\n- a\n\n### 其他\n结尾").unwrap();
        append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "前言\n### 随手记\n- a\n- 09:05 想法\n\n### 其他\n结尾"
        );
        assert_eq!(entries(vault.path()), ["2026-11-05.md"]);
    }

    #[test]
    fn a_note_that_is_not_utf8_is_left_alone() {
        let vault = TempDir::new().unwrap();
        let path = vault.path().join("2026-11-05.md");
        let original = b"\xff\xfe\x00gbk";
        fs::write(&path, original).unwrap();
        assert!(append_to_daily_note(vault.path(), "随手记", "想法", at(9, 5)).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn the_stop_time_picks_the_day() {
        let vault = TempDir::new().unwrap();
        let before_midnight = NaiveDate::from_ymd_opt(2026, 11, 5)
            .unwrap()
            .and_hms_opt(23, 59, 59)
            .unwrap();
        let path = append_to_daily_note(vault.path(), "随手记", "想法", before_midnight).unwrap();
        assert_eq!(path, vault.path().join("2026-11-05.md"));
        assert!(fs::read_to_string(&path).unwrap().contains("- 23:59 想法"));
    }

    const MID_SECTION: &str = "### 随手记\n- a\n### 其他\n";

    #[test]
    fn a_replace_recomputes_when_the_file_changes_under_it() {
        let vault = TempDir::new().unwrap();
        let path = vault.path().join("note.md");
        fs::write(&path, MID_SECTION).unwrap();

        let edited = Cell::new(false);
        insert_entry(&path, "随手记", "- x", || {
            if !edited.replace(true) {
                fs::write(&path, "### 随手记\n- a\n- 外部修改\n### 其他\n").unwrap();
            }
        })
        .unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "### 随手记\n- a\n- 外部修改\n- x\n### 其他\n"
        );
        assert_eq!(entries(vault.path()), ["note.md"]);
    }

    #[test]
    fn a_replace_that_keeps_conflicting_falls_back_to_the_end_of_the_file() {
        let vault = TempDir::new().unwrap();
        let path = vault.path().join("note.md");
        fs::write(&path, MID_SECTION).unwrap();

        let edits = Cell::new(0);
        insert_entry(&path, "随手记", "- x", || {
            edits.set(edits.get() + 1);
            let edited = format!("{MID_SECTION}{}\n", "外部修改".repeat(edits.get()));
            fs::write(&path, edited).unwrap();
        })
        .unwrap();

        assert_eq!(edits.get(), REPLACE_ATTEMPTS);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "{MID_SECTION}{}\n\n### 随手记\n- x\n",
                "外部修改".repeat(REPLACE_ATTEMPTS)
            )
        );
        assert_eq!(entries(vault.path()), ["note.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_note_stays_linked() {
        let vault = TempDir::new().unwrap();
        let target = vault.path().join("target.md");
        let link = vault.path().join("link.md");
        fs::write(&target, MID_SECTION).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        insert_entry(&link, "随手记", "- x", || {}).unwrap();

        assert!(link.is_symlink());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            format!("{MID_SECTION}\n### 随手记\n- x\n")
        );
    }

    #[test]
    fn concurrent_notes_all_land() {
        let vault = vault_with_template();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let vault = vault.path().to_path_buf();
                std::thread::spawn(move || {
                    append_to_daily_note(&vault, "随手记", &format!("条目{i}号"), at(9, 5)).unwrap()
                })
            })
            .collect();
        let paths: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let content = fs::read_to_string(&paths[0]).unwrap();
        for i in 0..16 {
            assert_eq!(content.matches(&format!("条目{i}号")).count(), 1);
        }
        assert_eq!(content.matches("### 随手记").count(), 1);
        assert!(content.starts_with(TEMPLATE));
    }

    // --- settings support

    #[test]
    fn registered_vaults_put_the_open_one_first() {
        let registry = r#"{"vaults": {
            "a": {"path": "/home/me/old", "ts": 1},
            "b": {"path": "/home/me/current", "ts": 2, "open": true},
            "c": {"ts": 3}
        }}"#;
        assert_eq!(
            registered_vaults(registry),
            ["/home/me/current", "/home/me/old"]
        );
    }

    #[test]
    fn an_unreadable_registry_lists_no_vaults() {
        assert!(registered_vaults("{broken").is_empty());
        assert!(registered_vaults("{}").is_empty());
    }

    #[test]
    fn a_blank_vault_setting_is_no_vault() {
        assert!(configured_vault(None).is_err());
        assert!(configured_vault(Some("  ")).is_err());
        assert_eq!(
            configured_vault(Some(" /vault ")).unwrap(),
            Path::new("/vault")
        );
    }
}
