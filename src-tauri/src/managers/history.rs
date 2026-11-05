use anyhow::{anyhow, Result};
use chrono::{DateTime, Local, Utc};
use log::{debug, error, info, warn};
use rusqlite::{params, Connection, OptionalExtension};
use rusqlite_migration::{MigrationDefinitionError, Migrations, M};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::fs;
use std::path::PathBuf;
use tauri::AppHandle;
use tauri_specta::Event;

use crate::language_detection::{LanguageDecision, LanguageSource};
use crate::stats::{DictationKind, DictationMetric, LearnedWordEvent, TypedChars, TypingBasis};

/// Database migrations for transcription history.
/// Each migration is applied in order. The library tracks which migrations
/// have been applied using SQLite's user_version pragma.
///
/// Note: For users upgrading from tauri-plugin-sql, migrate_from_tauri_plugin_sql()
/// converts the old _sqlx_migrations table tracking to the user_version pragma,
/// ensuring migrations don't re-run on existing databases.
static MIGRATIONS: &[M] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS transcription_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            file_name TEXT NOT NULL,
            timestamp INTEGER NOT NULL,
            saved BOOLEAN NOT NULL DEFAULT 0,
            title TEXT NOT NULL,
            transcription_text TEXT NOT NULL
        );",
    ),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_processed_text TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_prompt TEXT;"),
    M::up("ALTER TABLE transcription_history ADD COLUMN post_process_requested BOOLEAN NOT NULL DEFAULT 0;"),
    // Per-dictation performance metrics for the Stats page. Independent of
    // transcription_history on purpose: metrics survive history cleanup and
    // are recorded even when no WAV was saved.
    M::up("CREATE TABLE IF NOT EXISTS dictation_metrics (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp INTEGER NOT NULL,
            app_name TEXT,
            char_count INTEGER NOT NULL,
            transcribe_ms INTEGER NOT NULL,
            post_process_ms INTEGER NOT NULL,
            first_token_ms INTEGER,
            output_ms INTEGER NOT NULL,
            total_ms INTEGER NOT NULL,
            streamed BOOLEAN NOT NULL DEFAULT 0,
            post_processed BOOLEAN NOT NULL DEFAULT 0
        );"),
    M::up("CREATE TABLE IF NOT EXISTS learned_words (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp INTEGER NOT NULL,
            word TEXT NOT NULL,
            undone BOOLEAN NOT NULL DEFAULT 0
        );"),
    M::up("CREATE INDEX IF NOT EXISTS idx_dictation_metrics_timestamp ON dictation_metrics(timestamp);"),
    M::up("CREATE INDEX IF NOT EXISTS idx_learned_words_timestamp ON learned_words(timestamp);"),
    // Categorizes metrics: plain dictation, voice edit (rewrite of the
    // selected text), voice command (speech run as a shell command). Rows
    // from before the column existed are plain dictations.
    M::up("ALTER TABLE dictation_metrics ADD COLUMN kind TEXT NOT NULL DEFAULT 'dictation';"),
    // Voice-command execution history: one row per pipeline run, including
    // declines and errors, so "why didn't that run" is answerable later.
    M::up("CREATE TABLE IF NOT EXISTS voice_command_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            timestamp INTEGER NOT NULL,
            transcript TEXT NOT NULL,
            command TEXT,
            status TEXT NOT NULL,
            exit_code INTEGER
        );"),
    // Clock time the microphone recorded, and the characters that would have
    // been typed by hand, for the time-saved estimate. NULL on rows from before
    // they existed, which the estimate leaves out.
    M::up("ALTER TABLE dictation_metrics ADD COLUMN recording_ms INTEGER;"),
    M::up("ALTER TABLE dictation_metrics ADD COLUMN typed_cjk_chars INTEGER;"),
    M::up("ALTER TABLE dictation_metrics ADD COLUMN typed_other_chars INTEGER;"),
    // JSON object of filler word to how many times post-processing removed it.
    // Counts only, never the text. NULL when there was no cleanup to compare.
    M::up("ALTER TABLE dictation_metrics ADD COLUMN filler_removals TEXT;"),
];

/// Nullable columns added outside [`MIGRATIONS`]; see
/// [`HistoryManager::apply_migrations`].
const ADDED_COLUMNS: &[&str] = &["source_name", "language", "language_source"];

/// Every column a [`HistoryEntry`] is read from.
const ENTRY_COLUMNS: &str = "id, file_name, timestamp, saved, title, transcription_text, \
    post_processed_text, post_process_prompt, post_process_requested, source_name, language, \
    language_source";

/// Every column a [`DictationMetric`] is read from.
const METRIC_COLUMNS: &str = "timestamp, app_name, kind, char_count, transcribe_ms, \
    post_process_ms, first_token_ms, output_ms, total_ms, streamed, post_processed, \
    recording_ms, typed_cjk_chars, typed_other_chars, filler_removals";

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct PaginatedHistory {
    pub entries: Vec<HistoryEntry>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
#[serde(tag = "action")]
pub enum HistoryUpdatePayload {
    #[serde(rename = "added")]
    Added { entry: HistoryEntry },
    #[serde(rename = "updated")]
    Updated { entry: HistoryEntry },
    #[serde(rename = "deleted")]
    Deleted { id: i64 },
    #[serde(rename = "toggled")]
    Toggled { id: i64 },
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct HistoryEntry {
    pub id: i64,
    pub file_name: String,
    pub timestamp: i64,
    pub saved: bool,
    pub title: String,
    pub transcription_text: String,
    pub post_processed_text: Option<String>,
    pub post_process_prompt: Option<String>,
    pub post_process_requested: bool,
    /// The name of the file this entry was transcribed from; `None` for a
    /// dictation.
    pub source_name: Option<String>,
    /// The language it was transcribed in, when known.
    pub language: Option<String>,
    /// How that language was chosen; `None` before it was recorded.
    pub language_source: Option<LanguageSource>,
}

/// One voice-command run, for the execution history in settings.
#[derive(Clone, Debug, Serialize, Type)]
pub struct VoiceCommandHistoryRow {
    pub id: i64,
    /// Unix timestamp (seconds) of the run.
    pub timestamp: i64,
    /// What was dictated (redacted in logs, stored verbatim here).
    pub transcript: String,
    /// The command that ran (or was about to), when one existed.
    pub command: Option<String>,
    /// success | failed | cancelled | no_match | no_command | llm_error | spawn_error
    pub status: String,
    pub exit_code: Option<i32>,
}

pub struct HistoryManager {
    app_handle: AppHandle,
    recordings_dir: PathBuf,
    db_path: PathBuf,
}

/// A transcription's language as its two columns.
fn split_language(language: Option<LanguageDecision>) -> (Option<String>, Option<LanguageSource>) {
    match language {
        Some(decision) => (decision.language, Some(decision.source)),
        None => (None, None),
    }
}

impl HistoryManager {
    pub fn new(app_handle: &AppHandle) -> Result<Self> {
        // Create recordings directory in app data dir
        let app_data_dir = crate::portable::app_data_dir(app_handle)?;
        let recordings_dir = app_data_dir.join("recordings");
        let db_path = app_data_dir.join("history.db");

        // Ensure recordings directory exists
        if !recordings_dir.exists() {
            fs::create_dir_all(&recordings_dir)?;
            debug!("Created recordings directory: {:?}", recordings_dir);
        }

        let manager = Self {
            app_handle: app_handle.clone(),
            recordings_dir,
            db_path,
        };

        // Initialize database and run migrations synchronously
        manager.init_database()?;

        Ok(manager)
    }

    fn init_database(&self) -> Result<()> {
        info!("Initializing database at {:?}", self.db_path);

        let mut conn = Connection::open(&self.db_path)?;

        // Handle migration from tauri-plugin-sql to rusqlite_migration
        // tauri-plugin-sql used _sqlx_migrations table, rusqlite_migration uses user_version pragma
        self.migrate_from_tauri_plugin_sql(&conn)?;

        // Validate migrations in debug builds
        #[cfg(debug_assertions)]
        Migrations::new(MIGRATIONS.to_vec())
            .validate()
            .expect("Invalid migrations");

        // Get current version before migration
        let version_before: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        debug!("Database version before migration: {}", version_before);

        Self::apply_migrations(&mut conn)?;

        // Get version after migration
        let version_after: i32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if version_after > version_before {
            info!(
                "Database migrated from version {} to {}",
                version_before, version_after
            );
        } else {
            debug!("Database already at latest version {}", version_after);
        }

        Ok(())
    }

    /// Bring the schema up to date. A newer Handy's database opens as is:
    /// migrations only add columns, and every query names its columns.
    fn apply_migrations(conn: &mut Connection) -> Result<()> {
        match Migrations::new(MIGRATIONS.to_vec()).to_latest(conn) {
            Err(rusqlite_migration::Error::MigrationDefinition(
                MigrationDefinitionError::DatabaseTooFarAhead,
            )) => {
                warn!("history.db is from a newer version of Handy; opening it without migrating")
            }
            other => other?,
        }

        // Not a migration: a higher user_version makes released builds refuse
        // the database, while an extra nullable column is invisible to them.
        for column in ADDED_COLUMNS {
            if !Self::has_column(conn, column)? {
                conn.execute(
                    &format!("ALTER TABLE transcription_history ADD COLUMN {column} TEXT"),
                    [],
                )?;
                info!("Added the {column} column to transcription history");
            }
        }

        Ok(())
    }

    fn has_column(conn: &Connection, name: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('transcription_history') WHERE name = ?1",
            [name],
            |row| row.get(0),
        )?)
    }

    /// Migrate from tauri-plugin-sql's migration tracking to rusqlite_migration's.
    /// tauri-plugin-sql used a _sqlx_migrations table, while rusqlite_migration uses
    /// SQLite's user_version pragma. This function checks if the old system was in use
    /// and sets the user_version accordingly so migrations don't re-run.
    fn migrate_from_tauri_plugin_sql(&self, conn: &Connection) -> Result<()> {
        // Check if the old _sqlx_migrations table exists
        let has_sqlx_migrations: bool = conn
            .query_row(
                "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations'",
                [],
                |row| row.get(0),
            )
            .unwrap_or(false);

        if !has_sqlx_migrations {
            return Ok(());
        }

        // Check current user_version
        let current_version: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;

        if current_version > 0 {
            // Already migrated to rusqlite_migration system
            return Ok(());
        }

        // Get the highest version from the old migrations table
        let old_version: i32 = conn
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM _sqlx_migrations WHERE success = 1",
                [],
                |row| row.get(0),
            )
            .unwrap_or(0);

        if old_version > 0 {
            info!(
                "Migrating from tauri-plugin-sql (version {}) to rusqlite_migration",
                old_version
            );

            // Set user_version to match the old migration state
            conn.pragma_update(None, "user_version", old_version)?;

            // Optionally drop the old migrations table (keeping it doesn't hurt)
            // conn.execute("DROP TABLE IF EXISTS _sqlx_migrations", [])?;

            info!(
                "Migration tracking converted: user_version set to {}",
                old_version
            );
        }

        Ok(())
    }

    fn get_connection(&self) -> Result<Connection> {
        Ok(Connection::open(&self.db_path)?)
    }

    fn map_history_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryEntry> {
        Ok(HistoryEntry {
            id: row.get("id")?,
            file_name: row.get("file_name")?,
            timestamp: row.get("timestamp")?,
            saved: row.get("saved")?,
            title: row.get("title")?,
            transcription_text: row.get("transcription_text")?,
            post_processed_text: row.get("post_processed_text")?,
            post_process_prompt: row.get("post_process_prompt")?,
            post_process_requested: row.get("post_process_requested")?,
            source_name: row.get("source_name")?,
            language: row.get("language")?,
            language_source: row
                .get::<_, Option<String>>("language_source")?
                .as_deref()
                .and_then(LanguageSource::parse),
        })
    }

    fn map_voice_command_history_row(
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<VoiceCommandHistoryRow> {
        Ok(VoiceCommandHistoryRow {
            id: row.get("id")?,
            timestamp: row.get("timestamp")?,
            transcript: row.get("transcript")?,
            command: row.get("command")?,
            status: row.get("status")?,
            exit_code: row.get("exit_code")?,
        })
    }

    fn map_dictation_metric(row: &rusqlite::Row<'_>) -> rusqlite::Result<DictationMetric> {
        let count = |column: &str| -> rusqlite::Result<Option<u64>> {
            Ok(row.get::<_, Option<i64>>(column)?.map(|v| v.max(0) as u64))
        };
        let typing_basis = match (
            count("recording_ms")?,
            count("typed_cjk_chars")?,
            count("typed_other_chars")?,
        ) {
            (Some(recording_ms), Some(cjk), Some(other)) => Some(TypingBasis {
                recording_ms,
                typed: TypedChars { cjk, other },
            }),
            _ => None,
        };
        Ok(DictationMetric {
            timestamp: row.get("timestamp")?,
            app_name: row.get("app_name")?,
            kind: DictationKind::parse(&row.get::<_, String>("kind")?),
            char_count: row.get::<_, i64>("char_count")?.max(0) as u64,
            transcribe_ms: row.get::<_, i64>("transcribe_ms")?.max(0) as u64,
            post_process_ms: row.get::<_, i64>("post_process_ms")?.max(0) as u64,
            first_token_ms: row.get("first_token_ms")?,
            output_ms: row.get::<_, i64>("output_ms")?.max(0) as u64,
            total_ms: row.get::<_, i64>("total_ms")?.max(0) as u64,
            streamed: row.get("streamed")?,
            post_processed: row.get("post_processed")?,
            typing_basis,
            filler_removals: row
                .get::<_, Option<String>>("filler_removals")?
                .and_then(|json| serde_json::from_str(&json).ok()),
        })
    }

    pub fn recordings_dir(&self) -> &std::path::Path {
        &self.recordings_dir
    }

    /// Save a new history entry to the database.
    /// The WAV file should already have been written to the recordings directory.
    pub fn save_entry(
        &self,
        file_name: String,
        transcription_text: String,
        post_process_requested: bool,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        language: Option<LanguageDecision>,
    ) -> Result<HistoryEntry> {
        let (language, language_source) = split_language(language);
        let entry = self.insert_entry(HistoryEntry {
            id: 0,
            file_name,
            timestamp: Utc::now().timestamp(),
            saved: false,
            title: String::new(),
            transcription_text,
            post_processed_text,
            post_process_prompt,
            post_process_requested,
            source_name: None,
            language,
            language_source,
        })?;

        self.cleanup_old_entries()?;

        Ok(entry)
    }

    /// Save the entry for a file whose audio is already at `file_name`.
    /// Retention never removes it (only deleting it does); never
    /// post-processed.
    pub fn save_file_entry(&self, file_name: String, source_name: String) -> Result<HistoryEntry> {
        self.insert_entry(HistoryEntry {
            id: 0,
            file_name,
            timestamp: Utc::now().timestamp(),
            saved: false,
            title: String::new(),
            transcription_text: String::new(),
            post_processed_text: None,
            post_process_prompt: None,
            post_process_requested: false,
            source_name: Some(source_name),
            language: None,
            language_source: None,
        })
    }

    /// Insert `entry`, filling in its id and title, and announce it.
    fn insert_entry(&self, mut entry: HistoryEntry) -> Result<HistoryEntry> {
        entry.title = self.format_timestamp_title(entry.timestamp);

        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested,
                source_name,
                language,
                language_source
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                &entry.file_name,
                entry.timestamp,
                entry.saved,
                &entry.title,
                &entry.transcription_text,
                &entry.post_processed_text,
                &entry.post_process_prompt,
                entry.post_process_requested,
                &entry.source_name,
                &entry.language,
                entry.language_source.map(LanguageSource::as_str),
            ],
        )?;
        entry.id = conn.last_insert_rowid();

        debug!("Saved history entry with id {}", entry.id);

        // Emit typed event for real-time frontend updates
        if let Err(e) = (HistoryUpdatePayload::Added {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    /// Update an existing history entry with new transcription results (used by retry).
    pub fn update_transcription(
        &self,
        id: i64,
        transcription_text: String,
        post_processed_text: Option<String>,
        post_process_prompt: Option<String>,
        language: Option<LanguageDecision>,
    ) -> Result<HistoryEntry> {
        let (language, language_source) = split_language(language);
        let conn = self.get_connection()?;
        let updated = conn.execute(
            "UPDATE transcription_history
             SET transcription_text = ?1,
                 post_processed_text = ?2,
                 post_process_prompt = ?3,
                 language = ?4,
                 language_source = ?5
             WHERE id = ?6",
            params![
                transcription_text,
                post_processed_text,
                post_process_prompt,
                language,
                language_source.map(LanguageSource::as_str),
                id
            ],
        )?;

        if updated == 0 {
            return Err(anyhow!("History entry {} not found", id));
        }

        let entry = conn.query_row(
            &format!("SELECT {ENTRY_COLUMNS} FROM transcription_history WHERE id = ?1"),
            params![id],
            Self::map_history_entry,
        )?;

        debug!("Updated transcription for history entry {}", id);

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(entry)
    }

    pub fn cleanup_old_entries(&self) -> Result<()> {
        let retention_period = crate::settings::get_recording_retention_period(&self.app_handle);

        match retention_period {
            crate::settings::RecordingRetentionPeriod::Never => {
                // Don't delete anything
                Ok(())
            }
            crate::settings::RecordingRetentionPeriod::PreserveLimit => {
                // Use the old count-based logic with history_limit
                let limit = crate::settings::get_history_limit(&self.app_handle);
                self.cleanup_by_count(limit)
            }
            _ => {
                // Use time-based logic
                self.cleanup_by_time(retention_period)
            }
        }
    }

    fn delete_entries_and_files(&self, entries: &[(i64, String)]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }

        let conn = self.get_connection()?;
        let mut deleted_count = 0;

        for (id, file_name) in entries {
            // Delete database entry
            conn.execute(
                "DELETE FROM transcription_history WHERE id = ?1",
                params![id],
            )?;

            // Delete WAV file
            let file_path = self.recordings_dir.join(file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete WAV file {}: {}", file_name, e);
                } else {
                    debug!("Deleted old WAV file: {}", file_name);
                    deleted_count += 1;
                }
            }
        }

        Ok(deleted_count)
    }

    fn cleanup_by_count(&self, limit: usize) -> Result<()> {
        let conn = self.get_connection()?;

        // Unsaved dictations, newest first. Transcribed files are only ever
        // deleted explicitly, and don't count toward the limit.
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND source_name IS NULL ORDER BY timestamp DESC"
        )?;

        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries.push(row?);
        }

        if entries.len() > limit {
            let entries_to_delete = &entries[limit..];
            let deleted_count = self.delete_entries_and_files(entries_to_delete)?;

            if deleted_count > 0 {
                debug!("Cleaned up {} old history entries by count", deleted_count);
            }
        }

        Ok(())
    }

    fn cleanup_by_time(
        &self,
        retention_period: crate::settings::RecordingRetentionPeriod,
    ) -> Result<()> {
        let conn = self.get_connection()?;

        // Calculate cutoff timestamp (current time minus retention period)
        let now = Utc::now().timestamp();
        let cutoff_timestamp = match retention_period {
            crate::settings::RecordingRetentionPeriod::Days3 => now - (3 * 24 * 60 * 60), // 3 days in seconds
            crate::settings::RecordingRetentionPeriod::Weeks2 => now - (2 * 7 * 24 * 60 * 60), // 2 weeks in seconds
            crate::settings::RecordingRetentionPeriod::Months3 => now - (3 * 30 * 24 * 60 * 60), // 3 months in seconds (approximate)
            _ => unreachable!("Should not reach here"),
        };

        // Unsaved dictations older than the cutoff; transcribed files are only
        // ever deleted explicitly.
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history WHERE saved = 0 AND source_name IS NULL AND timestamp < ?1",
        )?;

        let rows = stmt.query_map(params![cutoff_timestamp], |row| {
            Ok((row.get::<_, i64>("id")?, row.get::<_, String>("file_name")?))
        })?;

        let mut entries_to_delete: Vec<(i64, String)> = Vec::new();
        for row in rows {
            entries_to_delete.push(row?);
        }

        let deleted_count = self.delete_entries_and_files(&entries_to_delete)?;

        if deleted_count > 0 {
            debug!(
                "Cleaned up {} old history entries based on retention period",
                deleted_count
            );
        }

        Ok(())
    }

    pub async fn get_history_entries(
        &self,
        cursor: Option<i64>,
        limit: Option<usize>,
    ) -> Result<PaginatedHistory> {
        let conn = self.get_connection()?;
        let limit = limit.map(|l| l.min(100));

        let mut entries: Vec<HistoryEntry> = match (cursor, limit) {
            (Some(cursor_id), Some(lim)) => {
                let fetch_count = (lim + 1) as i64;
                let mut stmt = conn.prepare(&format!(
                    "SELECT {ENTRY_COLUMNS}
                     FROM transcription_history
                     WHERE id < ?1
                     ORDER BY id DESC
                     LIMIT ?2"
                ))?;
                let result = stmt
                    .query_map(params![cursor_id, fetch_count], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
            (None, Some(lim)) => {
                let fetch_count = (lim + 1) as i64;
                let mut stmt = conn.prepare(&format!(
                    "SELECT {ENTRY_COLUMNS}
                     FROM transcription_history
                     ORDER BY id DESC
                     LIMIT ?1"
                ))?;
                let result = stmt
                    .query_map(params![fetch_count], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
            (_, None) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {ENTRY_COLUMNS}
                     FROM transcription_history
                     ORDER BY id DESC"
                ))?;
                let result = stmt
                    .query_map([], Self::map_history_entry)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                result
            }
        };

        let has_more = limit.is_some_and(|lim| entries.len() > lim);
        if has_more {
            entries.pop();
        }

        Ok(PaginatedHistory { entries, has_more })
    }

    #[cfg(test)]
    fn get_latest_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS}
             FROM transcription_history
             ORDER BY timestamp DESC
             LIMIT 1"
        ))?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    /// Get the latest dictation with non-empty transcription text. Files are
    /// left out: a long file's transcript is never the "last transcript".
    pub fn get_latest_completed_entry(&self) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        Self::get_latest_completed_entry_with_conn(&conn)
    }

    fn get_latest_completed_entry_with_conn(conn: &Connection) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS}
             FROM transcription_history
             WHERE transcription_text != '' AND source_name IS NULL
             ORDER BY timestamp DESC
             LIMIT 1"
        ))?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    pub async fn toggle_saved_status(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get current saved status
        let current_saved: bool = conn.query_row(
            "SELECT saved FROM transcription_history WHERE id = ?1",
            params![id],
            |row| row.get("saved"),
        )?;

        let new_saved = !current_saved;

        conn.execute(
            "UPDATE transcription_history SET saved = ?1 WHERE id = ?2",
            params![new_saved, id],
        )?;

        debug!("Toggled saved status for entry {}: {}", id, new_saved);

        // Emit history updated event
        if let Err(e) = (HistoryUpdatePayload::Toggled { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    pub fn get_audio_file_path(&self, file_name: &str) -> PathBuf {
        self.recordings_dir.join(file_name)
    }

    /// Persists one per-dictation metric row (Stats page).
    pub fn record_dictation_metric(&self, metric: &DictationMetric) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO dictation_metrics (
                timestamp, app_name, kind, char_count, transcribe_ms, post_process_ms,
                first_token_ms, output_ms, total_ms, streamed, post_processed,
                recording_ms, typed_cjk_chars, typed_other_chars, filler_removals
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                metric.timestamp,
                metric.app_name,
                metric.kind.as_str(),
                metric.char_count,
                metric.transcribe_ms,
                metric.post_process_ms,
                metric.first_token_ms,
                metric.output_ms,
                metric.total_ms,
                metric.streamed,
                metric.post_processed,
                metric.typing_basis.map(|basis| basis.recording_ms),
                metric.typing_basis.map(|basis| basis.typed.cjk),
                metric.typing_basis.map(|basis| basis.typed.other),
                metric
                    .filler_removals
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
            ],
        )?;
        Ok(())
    }

    /// Persists one row per newly learned word and returns their row ids so a
    /// later undo can mark exactly these rows undone.
    pub fn record_learned_words(&self, words: &[String]) -> Result<Vec<i64>> {
        if words.is_empty() {
            return Ok(Vec::new());
        }
        let timestamp = Utc::now().timestamp();
        let conn = self.get_connection()?;
        let mut ids = Vec::with_capacity(words.len());
        for word in words {
            conn.execute(
                "INSERT INTO learned_words (timestamp, word, undone) VALUES (?1, ?2, 0)",
                params![timestamp, word],
            )?;
            ids.push(conn.last_insert_rowid());
        }
        Ok(ids)
    }

    /// Marks the given learned-word rows as undone (their words were removed
    /// from the custom words again).
    pub fn mark_learned_words_undone(&self, row_ids: &[i64]) -> Result<()> {
        if row_ids.is_empty() {
            return Ok(());
        }
        let conn = self.get_connection()?;
        let placeholders = row_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("UPDATE learned_words SET undone = 1 WHERE id IN ({placeholders})");
        conn.execute(&sql, rusqlite::params_from_iter(row_ids.iter()))?;
        Ok(())
    }

    /// The distinct words ever learned from corrections and not undone —
    /// the "source" marker for the custom-word table.
    pub fn get_learned_word_set(&self) -> Result<Vec<String>> {
        let conn = self.get_connection()?;
        let mut stmt = conn
            .prepare("SELECT DISTINCT word FROM learned_words WHERE undone = 0 ORDER BY id DESC")?;
        let rows = stmt.query_map([], |row| row.get("word"))?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Persists one voice-command run (including declines and errors).
    pub fn record_voice_command_history(
        &self,
        transcript: &str,
        status: &str,
        command: Option<&str>,
        exit_code: Option<i32>,
    ) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "INSERT INTO voice_command_history (timestamp, transcript, command, status, exit_code)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                Utc::now().timestamp(),
                transcript,
                command,
                status,
                exit_code
            ],
        )?;
        Ok(())
    }

    /// The most recent voice-command runs, newest first.
    pub fn get_voice_command_history(&self, limit: usize) -> Result<Vec<VoiceCommandHistoryRow>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, timestamp, transcript, command, status, exit_code
             FROM voice_command_history
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(VoiceCommandHistoryRow {
                id: row.get("id")?,
                timestamp: row.get("timestamp")?,
                transcript: row.get("transcript")?,
                command: row.get("command")?,
                status: row.get("status")?,
                exit_code: row.get("exit_code")?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Deletes every voice-command history row.
    pub fn clear_voice_command_history(&self) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute("DELETE FROM voice_command_history", [])?;
        Ok(())
    }

    /// Metrics recorded at or after `since_ts` (unix seconds), any order.
    pub fn get_metrics_since(&self, since_ts: i64) -> Result<Vec<DictationMetric>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {METRIC_COLUMNS} FROM dictation_metrics WHERE timestamp >= ?1"
        ))?;
        let rows = stmt.query_map(params![since_ts], Self::map_dictation_metric)?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// All metric rows (for CSV export).
    pub fn get_all_metrics(&self) -> Result<Vec<DictationMetric>> {
        self.get_metrics_since(0)
    }

    /// The most recent learned words that were not undone.
    pub fn get_recent_learned_words(&self, limit: usize) -> Result<Vec<LearnedWordEvent>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT word, timestamp FROM learned_words WHERE undone = 0 ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(LearnedWordEvent {
                word: row.get("word")?,
                timestamp: row.get("timestamp")?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    pub async fn get_entry_by_id(&self, id: i64) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS}
             FROM transcription_history
             WHERE id = ?1"
        ))?;

        let entry = stmt.query_row([id], Self::map_history_entry).optional()?;

        Ok(entry)
    }

    pub async fn delete_entry(&self, id: i64) -> Result<()> {
        let conn = self.get_connection()?;

        // Get the entry to find the file name
        if let Some(entry) = self.get_entry_by_id(id).await? {
            // Delete the audio file first
            let file_path = self.get_audio_file_path(&entry.file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete audio file {}: {}", entry.file_name, e);
                    // Continue with database deletion even if file deletion fails
                }
            }
        }

        // Delete from database
        conn.execute(
            "DELETE FROM transcription_history WHERE id = ?1",
            params![id],
        )?;

        debug!("Deleted history entry with id: {}", id);

        // Emit history updated event
        if let Err(e) = (HistoryUpdatePayload::Deleted { id }).emit(&self.app_handle) {
            error!("Failed to emit history-updated event: {}", e);
        }

        Ok(())
    }

    fn format_timestamp_title(&self, timestamp: i64) -> String {
        if let Some(utc_datetime) = DateTime::from_timestamp(timestamp, 0) {
            // Convert UTC to local timezone
            let local_datetime = utc_datetime.with_timezone(&Local);
            local_datetime.format("%B %e, %Y - %l:%M%p").to_string()
        } else {
            format!("Recording {}", timestamp)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, Connection};

    fn setup_conn() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory db");
        conn.execute_batch(
            "CREATE TABLE transcription_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                file_name TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                saved BOOLEAN NOT NULL DEFAULT 0,
                title TEXT NOT NULL,
                transcription_text TEXT NOT NULL,
                post_processed_text TEXT,
                post_process_prompt TEXT,
                post_process_requested BOOLEAN NOT NULL DEFAULT 0,
                source_name TEXT,
                language TEXT,
                language_source TEXT
            );",
        )
        .expect("create transcription_history table");
        conn
    }

    fn insert_entry(conn: &Connection, timestamp: i64, text: &str, post_processed: Option<&str>) {
        conn.execute(
            "INSERT INTO transcription_history (
                file_name,
                timestamp,
                saved,
                title,
                transcription_text,
                post_processed_text,
                post_process_prompt,
                post_process_requested
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                format!("handy-{}.wav", timestamp),
                timestamp,
                false,
                format!("Recording {}", timestamp),
                text,
                post_processed,
                Option::<String>::None,
                false,
            ],
        )
        .expect("insert history entry");
    }

    fn user_version(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read user_version")
    }

    #[test]
    fn migrating_adds_columns_without_raising_the_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        HistoryManager::apply_migrations(&mut conn).expect("migrate");
        for column in ADDED_COLUMNS {
            assert!(HistoryManager::has_column(&conn, column).expect("read table info"));
        }
        assert_eq!(user_version(&conn), MIGRATIONS.len() as i32);

        // Opening it again changes nothing.
        HistoryManager::apply_migrations(&mut conn).expect("migrate again");
        assert_eq!(user_version(&conn), MIGRATIONS.len() as i32);
    }

    #[test]
    fn a_database_from_a_newer_handy_still_opens() {
        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        HistoryManager::apply_migrations(&mut conn).expect("migrate");
        conn.execute(
            "ALTER TABLE transcription_history ADD COLUMN from_the_future TEXT",
            [],
        )
        .expect("add newer column");
        conn.pragma_update(None, "user_version", MIGRATIONS.len() as i32 + 3)
            .expect("set newer version");

        HistoryManager::apply_migrations(&mut conn).expect("open newer database");
        insert_entry(&conn, 100, "still works", None);
        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("fetch latest entry")
            .expect("entry exists");
        assert_eq!(entry.transcription_text, "still works");
    }

    #[test]
    fn reads_the_language_and_ignores_an_unknown_source() {
        let conn = setup_conn();
        let latest = |source: &str| {
            conn.execute(
                "INSERT INTO transcription_history (file_name, timestamp, title, transcription_text, language, language_source)
                 VALUES ('a.wav', (SELECT COUNT(*) FROM transcription_history), 'a', 'hallo', 'de', ?1)",
                [source],
            )
            .expect("insert entry");
            HistoryManager::get_latest_entry_with_conn(&conn)
                .unwrap()
                .unwrap()
        };
        let entry = latest("detected");
        assert_eq!(entry.language.as_deref(), Some("de"));
        assert_eq!(entry.language_source, Some(LanguageSource::Detected));
        assert_eq!(latest("from_the_future").language_source, None);
    }

    #[test]
    fn get_latest_entry_returns_none_when_empty() {
        let conn = setup_conn();
        let entry = HistoryManager::get_latest_entry_with_conn(&conn).expect("fetch latest entry");
        assert!(entry.is_none());
    }

    #[test]
    fn get_latest_entry_returns_newest_entry() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "first", None);
        insert_entry(&conn, 200, "second", Some("processed"));

        let entry = HistoryManager::get_latest_entry_with_conn(&conn)
            .expect("fetch latest entry")
            .expect("entry exists");

        assert_eq!(entry.timestamp, 200);
        assert_eq!(entry.transcription_text, "second");
        assert_eq!(entry.post_processed_text.as_deref(), Some("processed"));
    }

    #[test]
    fn get_latest_completed_entry_skips_empty_entries() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "completed", None);
        insert_entry(&conn, 200, "", None);

        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("fetch latest completed entry")
            .expect("completed entry exists");

        assert_eq!(entry.timestamp, 100);
        assert_eq!(entry.transcription_text, "completed");
    }

    fn read_metric(conn: &Connection, timestamp: i64) -> DictationMetric {
        conn.query_row(
            &format!("SELECT {METRIC_COLUMNS} FROM dictation_metrics WHERE timestamp = ?1"),
            [timestamp],
            HistoryManager::map_dictation_metric,
        )
        .expect("read metric")
    }

    #[test]
    fn typing_basis_needs_all_of_its_columns() {
        use rusqlite_migration::Migrations;

        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        Migrations::new(MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("run migrations");
        let insert =
            |timestamp: i64, recording: Option<i64>, cjk: Option<i64>, other: Option<i64>| {
                conn.execute(
                    "INSERT INTO dictation_metrics (
                    timestamp, char_count, transcribe_ms, post_process_ms, output_ms, total_ms,
                    recording_ms, typed_cjk_chars, typed_other_chars
                ) VALUES (?1, 8, 1, 1, 1, 3, ?2, ?3, ?4)",
                    params![timestamp, recording, cjk, other],
                )
                .expect("insert metric");
            };
        insert(1, Some(4_000), Some(5), Some(3));
        insert(2, Some(4_000), None, Some(3));
        insert(3, None, Some(5), Some(3));

        let whole = read_metric(&conn, 1).typing_basis.expect("all columns set");
        assert_eq!(whole.recording_ms, 4_000);
        assert_eq!(whole.typed, TypedChars { cjk: 5, other: 3 });
        assert_eq!(read_metric(&conn, 2).typing_basis, None);
        assert_eq!(read_metric(&conn, 3).typing_basis, None);
    }

    #[test]
    fn filler_removals_keep_empty_apart_from_not_compared() {
        use rusqlite_migration::Migrations;

        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        Migrations::new(MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("run migrations");
        let insert = |timestamp: i64, removals: Option<&str>| {
            conn.execute(
                "INSERT INTO dictation_metrics (
                    timestamp, char_count, transcribe_ms, post_process_ms, output_ms, total_ms,
                    filler_removals
                ) VALUES (?1, 8, 1, 1, 1, 3, ?2)",
                params![timestamp, removals],
            )
            .expect("insert metric");
        };
        insert(1, Some(r#"{"那个":2}"#));
        insert(2, Some("{}"));
        insert(3, None);

        let removals = read_metric(&conn, 1).filler_removals.expect("compared");
        assert_eq!(removals.get("那个"), Some(&2));
        assert_eq!(
            read_metric(&conn, 2).filler_removals,
            Some(Default::default())
        );
        assert_eq!(read_metric(&conn, 3).filler_removals, None);
    }

    #[test]
    fn migrations_create_stats_tables_and_metric_rows_roundtrip() {
        use rusqlite_migration::Migrations;

        let mut conn = Connection::open_in_memory().expect("open in-memory db");
        Migrations::new(MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("run migrations");

        conn.execute(
            "INSERT INTO dictation_metrics (
                timestamp, app_name, char_count, transcribe_ms, post_process_ms,
                first_token_ms, output_ms, total_ms, streamed, post_processed
            ) VALUES (1000, 'Notes', 12, 300, 40, NULL, 60, 420, 0, 1)",
            [],
        )
        .expect("insert metric");
        conn.execute(
            "INSERT INTO dictation_metrics (
                timestamp, app_name, char_count, transcribe_ms, post_process_ms,
                first_token_ms, output_ms, total_ms, streamed, post_processed
            ) VALUES (900, NULL, 3, 100, 0, 25, 10, 140, 1, 0)",
            [],
        )
        .expect("insert streamed metric");
        conn.execute(
            "INSERT INTO dictation_metrics (
                timestamp, app_name, kind, char_count, transcribe_ms, post_process_ms,
                first_token_ms, output_ms, total_ms, streamed, post_processed
            ) VALUES (1002, 'Terminal', 'voice_command', 7, 90, 120, NULL, 30, 260, 0, 0)",
            [],
        )
        .expect("insert voice-command metric");

        let mut stmt = conn
            .prepare(&format!(
                "SELECT {METRIC_COLUMNS} FROM dictation_metrics WHERE timestamp >= ?1"
            ))
            .expect("prepare metric select");
        let metrics = stmt
            .query_map([895], HistoryManager::map_dictation_metric)
            .expect("query metrics")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect metrics");

        assert_eq!(metrics.len(), 3);
        // The timestamp index makes the scan return rows oldest-first.
        assert_eq!(metrics[0].app_name, None);
        assert!(metrics[0].streamed);
        assert_eq!(metrics[1].app_name.as_deref(), Some("Notes"));
        assert_eq!(metrics[1].char_count, 12);
        assert_eq!(metrics[1].first_token_ms, None);
        assert!(metrics[1].post_processed);
        assert!(!metrics[1].streamed);
        // Rows written before the kind column existed default to dictations.
        assert_eq!(metrics[1].kind, crate::stats::DictationKind::Dictation);
        // Explicit kinds round-trip through the string column.
        assert_eq!(metrics[2].kind, crate::stats::DictationKind::VoiceCommand);
        // Rows written before these columns existed have no estimate to give.
        assert!(metrics.iter().all(|m| m.typing_basis.is_none()));
        assert!(metrics.iter().all(|m| m.filler_removals.is_none()));

        // Voice-command history: rows persist newest-first and clear.
        conn.execute(
            "INSERT INTO voice_command_history (timestamp, transcript, command, status, exit_code)
             VALUES (2000, '搜索 深度学习', 'open \"?q=深度学习\"', 'success', 0)",
            [],
        )
        .expect("insert voice-command history");
        conn.execute(
            "INSERT INTO voice_command_history (timestamp, transcript, command, status, exit_code)
             VALUES (2001, '不认识的话', NULL, 'no_match', NULL)",
            [],
        )
        .expect("insert declined run");
        let mut stmt = conn
            .prepare(
                "SELECT id, timestamp, transcript, command, status, exit_code
                 FROM voice_command_history ORDER BY id DESC",
            )
            .expect("prepare history select");
        let history = stmt
            .query_map([], HistoryManager::map_voice_command_history_row)
            .expect("query history")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect history");
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].transcript, "不认识的话");
        assert_eq!(history[0].command, None);
        assert_eq!(history[1].status, "success");
        assert_eq!(history[1].exit_code, Some(0));
        conn.execute("DELETE FROM voice_command_history", [])
            .expect("clear history");

        // Learned-words table: rows persist and undo marks them.
        conn.execute(
            "INSERT INTO learned_words (timestamp, word, undone) VALUES (1000, 'handy', 0)",
            [],
        )
        .expect("insert learned word");
        conn.execute(
            "INSERT INTO learned_words (timestamp, word, undone) VALUES (1001, 'world', 0)",
            [],
        )
        .expect("insert learned word");
        conn.execute(
            "UPDATE learned_words SET undone = 1 WHERE word = 'handy'",
            [],
        )
        .expect("mark undone");
        let mut stmt = conn
            .prepare("SELECT word FROM learned_words WHERE undone = 0 ORDER BY id DESC")
            .expect("prepare learned select");
        let words: Vec<String> = stmt
            .query_map([], |row| row.get("word"))
            .expect("query learned words")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect learned words");
        assert_eq!(words, vec!["world".to_string()]);
    }

    #[test]
    fn get_latest_completed_entry_skips_files() {
        let conn = setup_conn();
        insert_entry(&conn, 100, "dictated", None);
        conn.execute(
            "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text, source_name)
             VALUES ('handy-file-1.wav', 200, 1, 'file', 'from a file', 'talk.mp3')",
            [],
        )
        .expect("insert file entry");

        let entry = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .expect("fetch latest completed entry")
            .expect("completed entry exists");

        assert_eq!(entry.transcription_text, "dictated");
    }
}
