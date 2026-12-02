use anyhow::Result;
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
    M::up(
        "CREATE TABLE IF NOT EXISTS transcription_versions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            history_entry_id INTEGER NOT NULL,
            text TEXT NOT NULL,
            prompt TEXT,
            timestamp INTEGER NOT NULL,
            FOREIGN KEY (history_entry_id) REFERENCES transcription_history(id) ON DELETE CASCADE
        );",
    ),
    M::up(
        "CREATE INDEX IF NOT EXISTS idx_transcription_versions_entry_id ON transcription_versions(history_entry_id);",
    ),
    M::up("ALTER TABLE transcription_versions ADD COLUMN model_name TEXT;"),
    M::up("ALTER TABLE transcription_versions ADD COLUMN target TEXT NOT NULL DEFAULT 'post_processed';"),
    M::up("ALTER TABLE transcription_history ADD COLUMN source TEXT NOT NULL DEFAULT 'voice';"),
    M::up(
        "CREATE TABLE IF NOT EXISTS document_tabs (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            content TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            is_archived INTEGER NOT NULL DEFAULT 0
        );",
    ),
    M::up("ALTER TABLE document_tabs ADD COLUMN history_entry_id INTEGER;"),
    M::up("ALTER TABLE document_tabs ADD COLUMN auto_labeled INTEGER NOT NULL DEFAULT 0;"),
];

/// Nullable columns added outside [`MIGRATIONS`]; see
/// [`HistoryManager::apply_migrations`].
const ADDED_COLUMNS: &[&str] = &[
    "source_name",
    "language",
    "language_source",
    "original_transcription_text",
];

/// Every column a [`HistoryEntry`] is read from.
const ENTRY_COLUMNS: &str = "id, file_name, timestamp, saved, title, transcription_text, \
    post_processed_text, post_process_prompt, post_process_requested, source, source_name, \
    language, language_source, \
    (SELECT COUNT(*) FROM transcription_versions WHERE history_entry_id = transcription_history.id) AS version_count";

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
    pub version_count: i64,
    pub source: String,
    /// Imported file name; absent for dictations and text documents.
    pub source_name: Option<String>,
    pub language: Option<String>,
    pub language_source: Option<LanguageSource>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct DocumentTab {
    pub id: String,
    pub title: String,
    pub content: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub history_entry_id: Option<i64>,
    pub auto_labeled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct TranscriptionVersion {
    pub id: i64,
    pub history_entry_id: i64,
    pub text: String,
    pub prompt: Option<String>,
    pub model_name: Option<String>,
    pub target: String,
    pub timestamp: i64,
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

        let mut conn = Self::open_connection(&self.db_path)?;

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

    fn repair_legacy_insiders_schema(conn: &Connection) -> Result<()> {
        let current_version: i32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !(8..=MIGRATIONS.len() as i32).contains(&current_version)
            || !Self::table_exists(conn, "transcription_versions")?
            || !Self::column_exists(conn, "transcription_history", "source")?
        {
            return Ok(());
        }

        // Early insiders had eight migrations, before post_process_requested
        // was inserted at position four. Old repairs also stamped twelve
        // without creating document_tabs. Resume from the actual tab schema.
        let tx = conn.unchecked_transaction()?;
        if !Self::column_exists(&tx, "transcription_history", "post_process_requested")? {
            tx.execute(
                "ALTER TABLE transcription_history ADD COLUMN post_process_requested BOOLEAN NOT NULL DEFAULT 0",
                [],
            )?;
        }
        let version = if !Self::table_exists(&tx, "document_tabs")? {
            9
        } else if !Self::column_exists(&tx, "document_tabs", "history_entry_id")? {
            10
        } else if !Self::column_exists(&tx, "document_tabs", "auto_labeled")? {
            11
        } else {
            12
        };
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_transcription_versions_entry_id ON transcription_versions(history_entry_id)",
            [],
        )?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
        Ok(())
    }

    /// Keep the insiders migration sequence and add nullable metadata without
    /// changing its version. Newer additive schemas remain readable.
    fn apply_migrations(conn: &mut Connection) -> Result<()> {
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Self::migrate_from_tauri_plugin_sql(conn)?;
        Self::repair_legacy_insiders_schema(conn)?;
        match Migrations::new(MIGRATIONS.to_vec()).to_latest(conn) {
            Err(rusqlite_migration::Error::MigrationDefinition(
                MigrationDefinitionError::DatabaseTooFarAhead,
            )) => warn!("history.db is newer; opening it without numbered migrations"),
            other => other?,
        }
        let tx = conn.transaction()?;
        for column in ADDED_COLUMNS {
            if !Self::column_exists(&tx, "transcription_history", column)? {
                tx.execute(
                    &format!("ALTER TABLE transcription_history ADD COLUMN {column} TEXT"),
                    [],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )?)
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
            params![table, column],
            |row| row.get(0),
        )?)
    }

    /// Migrate from tauri-plugin-sql's migration tracking to rusqlite_migration's.
    /// tauri-plugin-sql used a _sqlx_migrations table, while rusqlite_migration uses
    /// SQLite's user_version pragma. This function checks if the old system was in use
    /// and sets the user_version accordingly so migrations don't re-run.
    fn migrate_from_tauri_plugin_sql(conn: &Connection) -> Result<()> {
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

    fn open_connection(path: &std::path::Path) -> Result<Connection> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(conn)
    }

    fn get_connection(&self) -> Result<Connection> {
        Self::open_connection(&self.db_path)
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
            version_count: row.get("version_count")?,
            source: row.get("source")?,
            source_name: row.get("source_name")?,
            language: row.get("language")?,
            language_source: row
                .get::<_, Option<String>>("language_source")?
                .as_deref()
                .and_then(LanguageSource::parse),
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
            version_count: 0,
            source: "voice".to_string(),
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
            version_count: 0,
            source: "voice".to_string(),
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
                file_name, timestamp, saved, title, transcription_text,
                post_processed_text, post_process_prompt, post_process_requested,
                source, source_name, language, language_source
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &entry.file_name,
                entry.timestamp,
                entry.saved,
                &entry.title,
                &entry.transcription_text,
                &entry.post_processed_text,
                &entry.post_process_prompt,
                entry.post_process_requested,
                &entry.source,
                &entry.source_name,
                &entry.language,
                entry.language_source.map(LanguageSource::as_str),
            ],
        )?;
        entry.id = conn.last_insert_rowid();
        if let Err(e) = (HistoryUpdatePayload::Added {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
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
        let conn = self.get_connection()?;
        let entry = Self::update_transcription_with_conn(
            &conn,
            id,
            &transcription_text,
            post_processed_text.as_deref(),
            post_process_prompt.as_deref(),
            language,
        )?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    fn update_transcription_with_conn(
        conn: &Connection,
        id: i64,
        transcription_text: &str,
        post_processed_text: Option<&str>,
        post_process_prompt: Option<&str>,
        language: Option<LanguageDecision>,
    ) -> Result<HistoryEntry> {
        let (language, language_source) = split_language(language);
        let updated = conn.execute(
            "UPDATE transcription_history
             SET original_transcription_text = COALESCE(
                     original_transcription_text, NULLIF(transcription_text, '')),
                 transcription_text = ?1,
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
                id,
            ],
        )?;
        if updated == 0 {
            return Err(anyhow::anyhow!("History entry {} not found", id));
        }
        Self::get_entry_by_id_with_conn(conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after transcription", id))
    }

    /// Save a text operation result to history (no audio file)
    pub fn save_text_operation(
        &self,
        input_text: String,
        result_text: String,
        prompt_name: String,
    ) -> Result<HistoryEntry> {
        self.insert_entry(HistoryEntry {
            id: 0,
            file_name: format!("text-op-{}", Utc::now().timestamp()),
            timestamp: Utc::now().timestamp(),
            saved: false,
            title: String::new(),
            transcription_text: input_text,
            post_process_requested: false,
            post_processed_text: Some(result_text),
            post_process_prompt: Some(prompt_name),
            version_count: 0,
            source: "text".to_string(),
            source_name: None,
            language: None,
            language_source: None,
        })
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
            let affected = conn.execute(
                "DELETE FROM transcription_history WHERE id = ?1",
                params![id],
            )?;
            if affected == 0 {
                continue;
            }
            deleted_count += affected;

            // Delete WAV file
            let file_path = self.recordings_dir.join(file_name);
            if file_path.exists() {
                if let Err(e) = fs::remove_file(&file_path) {
                    error!("Failed to delete WAV file {}: {}", file_name, e);
                } else {
                    debug!("Deleted old WAV file: {}", file_name);
                }
            }

            if let Err(e) = (HistoryUpdatePayload::Deleted { id: *id }).emit(&self.app_handle) {
                error!("Failed to emit history update event: {}", e);
            }
        }

        Ok(deleted_count)
    }

    fn cleanup_by_count(&self, limit: usize) -> Result<()> {
        let conn = self.get_connection()?;
        let entries = Self::retention_entries(&conn, limit, None)?;
        let deleted_count = self.delete_entries_and_files(&entries)?;
        debug!("Cleaned up {} old history entries by count", deleted_count);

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

        let entries_to_delete = Self::retention_entries(&conn, 0, Some(cutoff_timestamp))?;

        let deleted_count = self.delete_entries_and_files(&entries_to_delete)?;

        if deleted_count > 0 {
            debug!(
                "Cleaned up {} old history entries based on retention period",
                deleted_count
            );
        }

        Ok(())
    }

    fn retention_entries(
        conn: &Connection,
        keep_count: usize,
        cutoff: Option<i64>,
    ) -> Result<Vec<(i64, String)>> {
        let mut stmt = conn.prepare(
            "SELECT id, file_name FROM transcription_history
             WHERE saved = 0 AND source = 'voice' AND source_name IS NULL
               AND (?1 IS NULL OR timestamp < ?1)
             ORDER BY timestamp DESC, id DESC LIMIT -1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![cutoff, i64::try_from(keep_count)?], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    pub async fn get_history_entries(
        &self,
        source: Option<&str>,
        cursor: Option<i64>,
        limit: Option<usize>,
    ) -> Result<PaginatedHistory> {
        let conn = self.get_connection()?;
        Self::get_history_entries_with_conn(&conn, source, cursor, limit)
    }

    fn get_history_entries_with_conn(
        conn: &Connection,
        source: Option<&str>,
        cursor: Option<i64>,
        limit: Option<usize>,
    ) -> Result<PaginatedHistory> {
        let limit = limit.map(|limit| limit.min(100));
        let fetch_count = limit.map_or(-1, |limit| (limit + 1) as i64);
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM transcription_history
             WHERE (?1 IS NULL OR source = ?1) AND (?2 IS NULL OR id < ?2)
             ORDER BY id DESC LIMIT ?3"
        ))?;
        let mut entries = stmt
            .query_map(
                params![source, cursor, fetch_count],
                Self::map_history_entry,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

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
             WHERE transcription_text != '' AND source = 'voice' AND source_name IS NULL
             ORDER BY timestamp DESC, id DESC
             LIMIT 1"
        ))?;

        let entry = stmt.query_row([], Self::map_history_entry).optional()?;
        Ok(entry)
    }

    pub async fn toggle_saved_status(&self, id: i64) -> Result<HistoryEntry> {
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

        let entry = Self::get_entry_by_id_with_conn(&conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after toggle", id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    pub fn get_audio_file_path(&self, file_name: &str) -> PathBuf {
        self.recordings_dir.join(file_name)
    }

    pub async fn get_entry_by_id(&self, id: i64) -> Result<Option<HistoryEntry>> {
        let conn = self.get_connection()?;
        Self::get_entry_by_id_with_conn(&conn, id)
    }

    fn get_entry_by_id_with_conn(conn: &Connection, id: i64) -> Result<Option<HistoryEntry>> {
        let mut stmt = conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM transcription_history WHERE id = ?1"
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
        let affected = conn.execute(
            "DELETE FROM transcription_history WHERE id = ?1",
            params![id],
        )?;
        if affected == 0 {
            return Err(anyhow::anyhow!("History entry {} not found", id));
        }

        debug!("Deleted history entry with id: {}", id);

        if let Err(e) = (HistoryUpdatePayload::Deleted { id }).emit(&self.app_handle) {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(())
    }

    /// Save a version and update post-processed text atomically in a single transaction
    pub fn save_version_and_update(
        &self,
        id: i64,
        text: &str,
        prompt: &str,
        model_name: Option<&str>,
    ) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        Self::save_version_with_conn(&mut conn, id, text, prompt, model_name, true)?;

        let entry = Self::get_entry_by_id_with_conn(&conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after update", id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    /// Save an alternate post-processed version without changing the active transcript.
    pub fn save_version(
        &self,
        id: i64,
        text: &str,
        prompt: &str,
        model_name: Option<&str>,
    ) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        Self::save_version_with_conn(&mut conn, id, text, prompt, model_name, false)?;

        let entry = Self::get_entry_by_id_with_conn(&conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after version save", id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    fn save_version_with_conn(
        conn: &mut Connection,
        id: i64,
        text: &str,
        prompt: &str,
        model_name: Option<&str>,
        update_entry: bool,
    ) -> Result<()> {
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO transcription_versions (history_entry_id, text, prompt, model_name, target, timestamp)
             VALUES (?1, ?2, ?3, ?4, 'post_processed', ?5)",
            params![id, text, prompt, model_name, Utc::now().timestamp()],
        )?;
        if update_entry {
            tx.execute(
                "UPDATE transcription_history SET post_processed_text = ?1, post_process_prompt = ?2 WHERE id = ?3",
                params![text, prompt, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Save a manual text edit with version tracking.
    /// `target` must be `"transcription"` or `"post_processed"`.
    pub fn update_entry_text(&self, id: i64, target: &str, new_text: &str) -> Result<HistoryEntry> {
        let mut conn = self.get_connection()?;
        Self::update_entry_text_with_conn(&mut conn, id, target, new_text)?;

        let entry = Self::get_entry_by_id_with_conn(&conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after edit", id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    fn update_entry_text_with_conn(
        conn: &mut Connection,
        id: i64,
        target: &str,
        new_text: &str,
    ) -> Result<()> {
        let update_sql = match target {
            "transcription" => "UPDATE transcription_history
                SET original_transcription_text = COALESCE(original_transcription_text, transcription_text),
                    transcription_text = ?1 WHERE id = ?2",
            "post_processed" => "UPDATE transcription_history SET post_processed_text = ?1 WHERE id = ?2",
            _ => return Err(anyhow::anyhow!("Invalid target: {}", target)),
        };
        let tx = conn.transaction()?;
        if tx.execute(update_sql, params![new_text, id])? == 0 {
            return Err(anyhow::anyhow!("History entry {} not found", id));
        }
        tx.execute(
            "INSERT INTO transcription_versions (history_entry_id, text, prompt, model_name, target, timestamp)
             VALUES (?1, ?2, NULL, 'Manual edit', ?3, ?4)",
            params![id, new_text, target, Utc::now().timestamp()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn rename_history_entry(&self, id: i64, title: &str) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;

        let affected = conn.execute(
            "UPDATE transcription_history SET title = ?1 WHERE id = ?2",
            params![title, id],
        )?;

        if affected == 0 {
            return Err(anyhow::anyhow!("History entry {} not found", id));
        }

        let entry = Self::get_entry_by_id_with_conn(&conn, id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after rename", id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    /// Restore a previous version or the original transcription.
    /// If `version_id` is Some, restores that version's text and prompt.
    /// If `version_id` is None, restores the first raw text and clears enhancement.
    /// The transcription_versions table is never modified — it's append-only history.
    pub fn restore_version(&self, entry_id: i64, version_id: Option<i64>) -> Result<HistoryEntry> {
        let conn = self.get_connection()?;
        Self::restore_version_with_conn(&conn, entry_id, version_id)?;

        let entry = Self::get_entry_by_id_with_conn(&conn, entry_id)?
            .ok_or_else(|| anyhow::anyhow!("History entry {} not found after restore", entry_id))?;

        if let Err(e) = (HistoryUpdatePayload::Updated {
            entry: entry.clone(),
        })
        .emit(&self.app_handle)
        {
            error!("Failed to emit history update event: {}", e);
        }

        Ok(entry)
    }

    fn restore_version_with_conn(
        conn: &Connection,
        entry_id: i64,
        version_id: Option<i64>,
    ) -> Result<()> {
        let affected = match version_id {
            None => conn.execute(
                "UPDATE transcription_history
                 SET transcription_text = COALESCE(original_transcription_text, transcription_text),
                     post_processed_text = NULL, post_process_prompt = NULL WHERE id = ?1",
                [entry_id],
            )?,
            Some(version_id) => {
                let (text, prompt, target): (String, Option<String>, String) = conn
                    .query_row(
                        "SELECT text, prompt, target FROM transcription_versions
                         WHERE id = ?1 AND history_entry_id = ?2",
                        params![version_id, entry_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?
                    .ok_or_else(|| anyhow::anyhow!("VERSION_NOT_FOUND"))?;
                if target == "transcription" {
                    conn.execute(
                        "UPDATE transcription_history
                         SET original_transcription_text = COALESCE(original_transcription_text, transcription_text),
                             transcription_text = ?1 WHERE id = ?2",
                        params![text, entry_id],
                    )?
                } else {
                    conn.execute(
                        "UPDATE transcription_history SET post_processed_text = ?1, post_process_prompt = ?2 WHERE id = ?3",
                        params![text, prompt, entry_id],
                    )?
                }
            }
        };
        if affected == 0 {
            return Err(anyhow::anyhow!("History entry {} not found", entry_id));
        }
        Ok(())
    }

    /// Get all post-processing versions for a history entry
    pub fn get_versions(&self, history_entry_id: i64) -> Result<Vec<TranscriptionVersion>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, history_entry_id, text, prompt, model_name, target, timestamp FROM transcription_versions WHERE history_entry_id = ?1 ORDER BY timestamp ASC, id ASC",
        )?;

        let rows = stmt.query_map(params![history_entry_id], |row| {
            Ok(TranscriptionVersion {
                id: row.get("id")?,
                history_entry_id: row.get("history_entry_id")?,
                text: row.get("text")?,
                prompt: row.get("prompt")?,
                model_name: row.get("model_name")?,
                target: row.get("target")?,
                timestamp: row.get("timestamp")?,
            })
        })?;

        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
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

    // --- Document Tab CRUD ---

    pub fn create_document_tab(&self, id: String, title: String) -> Result<DocumentTab> {
        let conn = self.get_connection()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "INSERT INTO document_tabs (id, title, content, created_at, updated_at) VALUES (?1, ?2, '', ?3, ?3)",
            params![id, title, now],
        )?;
        Ok(DocumentTab {
            id,
            title,
            content: String::new(),
            created_at: now,
            updated_at: now,
            history_entry_id: None,
            auto_labeled: false,
        })
    }

    pub fn get_open_tabs(&self) -> Result<Vec<DocumentTab>> {
        let conn = self.get_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, title, content, created_at, updated_at, history_entry_id, auto_labeled FROM document_tabs WHERE is_archived = 0 ORDER BY created_at ASC",
        )?;
        let tabs = stmt
            .query_map([], |row| {
                Ok(DocumentTab {
                    id: row.get("id")?,
                    title: row.get("title")?,
                    content: row.get("content")?,
                    created_at: row.get("created_at")?,
                    updated_at: row.get("updated_at")?,
                    history_entry_id: row.get("history_entry_id")?,
                    auto_labeled: row.get::<_, i32>("auto_labeled").unwrap_or(0) != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tabs)
    }

    pub fn get_document_tab(&self, id: &str) -> Result<Option<DocumentTab>> {
        let conn = self.get_connection()?;
        let tab = conn.query_row(
            "SELECT id, title, content, created_at, updated_at, history_entry_id, auto_labeled FROM document_tabs WHERE id = ?1 AND is_archived = 0",
            params![id],
            |row| {
                Ok(DocumentTab {
                    id: row.get("id")?,
                    title: row.get("title")?,
                    content: row.get("content")?,
                    created_at: row.get("created_at")?,
                    updated_at: row.get("updated_at")?,
                    history_entry_id: row.get("history_entry_id")?,
                    auto_labeled: row.get::<_, i32>("auto_labeled").unwrap_or(0) != 0,
                })
            },
        ).optional()?;
        Ok(tab)
    }

    pub fn update_document_tab(&self, id: &str, content: &str) -> Result<()> {
        let conn = self.get_connection()?;
        let now = Utc::now().timestamp();
        conn.execute(
            "UPDATE document_tabs SET content = ?1, updated_at = ?2 WHERE id = ?3 AND is_archived = 0",
            params![content, now, id],
        )?;
        Ok(())
    }

    pub fn rename_document_tab(&self, id: &str, title: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE document_tabs SET title = ?1 WHERE id = ?2 AND is_archived = 0",
            params![title, id],
        )?;
        Ok(())
    }

    pub fn link_tab_to_history_entry(&self, tab_id: &str, entry_id: i64) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE document_tabs SET history_entry_id = ?1, auto_labeled = 1 WHERE id = ?2",
            params![entry_id, tab_id],
        )?;
        Ok(())
    }

    pub fn mark_tab_auto_labeled(&self, id: &str) -> Result<()> {
        let conn = self.get_connection()?;
        conn.execute(
            "UPDATE document_tabs SET auto_labeled = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn ensure_tab_history_entry(&self, tab_id: &str, initial_text: &str) -> Result<i64> {
        let mut conn = self.get_connection()?;

        let existing: Option<i64> = conn
            .query_row(
                "SELECT history_entry_id FROM document_tabs WHERE id = ?1 AND is_archived = 0",
                params![tab_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        if let Some(entry_id) = existing {
            return Ok(entry_id);
        }

        let title: String = conn.query_row(
            "SELECT title FROM document_tabs WHERE id = ?1",
            params![tab_id],
            |row| row.get(0),
        )?;

        let timestamp = Utc::now().timestamp();
        let file_name = format!("tab-{}", tab_id);

        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO transcription_history (
                file_name, timestamp, saved, title, transcription_text,
                post_processed_text, post_process_prompt, post_process_requested, source
            ) VALUES (?1, ?2, 0, ?3, ?4, NULL, NULL, 0, 'text')",
            params![file_name, timestamp, title, initial_text],
        )?;
        let entry_id = tx.last_insert_rowid();
        tx.execute(
            "UPDATE document_tabs SET history_entry_id = ?1 WHERE id = ?2",
            params![entry_id, tab_id],
        )?;
        tx.commit()?;

        debug!("Created history entry {} for tab {}", entry_id, tab_id);
        Ok(entry_id)
    }

    pub fn save_tab_version(
        &self,
        tab_id: &str,
        text: &str,
        prompt: &str,
        model_name: Option<&str>,
    ) -> Result<i64> {
        let conn = self.get_connection()?;

        let history_entry_id: Option<i64> = conn
            .query_row(
                "SELECT history_entry_id FROM document_tabs WHERE id = ?1 AND is_archived = 0",
                params![tab_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        let entry_id = history_entry_id
            .ok_or_else(|| anyhow::anyhow!("Tab {} has no linked history entry", tab_id))?;

        drop(conn);
        self.save_version_and_update(entry_id, text, prompt, model_name)?;

        Ok(entry_id)
    }

    pub fn close_document_tab(&self, id: &str, archive: bool) -> Result<Option<HistoryEntry>> {
        if archive {
            let tab = self.get_document_tab(id)?;
            if let Some(tab) = tab {
                if !tab.content.is_empty() {
                    if let Some(entry_id) = tab.history_entry_id {
                        // Archive the current document as its active version,
                        // not by overwriting the original input.
                        let entry =
                            self.update_entry_text(entry_id, "post_processed", &tab.content)?;
                        let conn = self.get_connection()?;
                        conn.execute(
                            "UPDATE document_tabs SET is_archived = 1 WHERE id = ?1",
                            params![id],
                        )?;
                        return Ok(Some(entry));
                    }

                    let entry = self.save_text_operation(tab.content, String::new(), tab.title)?;

                    let conn = self.get_connection()?;
                    conn.execute(
                        "UPDATE document_tabs SET is_archived = 1 WHERE id = ?1",
                        params![id],
                    )?;

                    return Ok(Some(entry));
                }
            }
        }

        let conn = self.get_connection()?;
        conn.execute("DELETE FROM document_tabs WHERE id = ?1", params![id])?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_conn() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open database");
        HistoryManager::apply_migrations(&mut conn).expect("migrate database");
        conn
    }

    fn insert_entry(conn: &Connection, timestamp: i64, text: &str) -> i64 {
        conn.execute(
            "INSERT INTO transcription_history (file_name, timestamp, title, transcription_text)
             VALUES (?1, ?2, 'Recording', ?3)",
            params![format!("handy-{timestamp}.wav"), timestamp, text],
        )
        .expect("insert history");
        conn.last_insert_rowid()
    }

    fn entry(conn: &Connection, id: i64) -> HistoryEntry {
        HistoryManager::get_entry_by_id_with_conn(conn, id)
            .expect("read history")
            .expect("history exists")
    }

    fn version(conn: &Connection) -> i32 {
        conn.pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read schema version")
    }

    fn seed_linked_history(conn: &Connection) -> i64 {
        let id = insert_entry(conn, 100, "original input");
        conn.execute(
            "UPDATE transcription_history SET saved = 1, source = 'text',
                 post_processed_text = 'active output', post_process_prompt = 'active prompt'
             WHERE id = ?1",
            [id],
        )
        .expect("set history details");
        conn.execute(
            "INSERT INTO transcription_versions
             (id, history_entry_id, text, prompt, model_name, target, timestamp)
             VALUES (41, ?1, 'comparison output', 'comparison prompt', 'model', 'post_processed', 101)",
            [id],
        )
        .expect("insert comparison version");
        conn.execute(
            "INSERT INTO document_tabs
             (id, title, content, created_at, updated_at, history_entry_id, auto_labeled)
             VALUES ('tab', 'Document', 'unsaved document content', 100, 102, ?1, 1)",
            [id],
        )
        .expect("insert linked document");
        id
    }

    fn assert_linked_history(conn: &Connection, id: i64) {
        let history = entry(conn, id);
        assert!(history.saved);
        assert_eq!(history.source, "text");
        assert_eq!(history.transcription_text, "original input");
        assert_eq!(
            history.post_processed_text.as_deref(),
            Some("active output")
        );
        assert_eq!(history.version_count, 1);
        let stored: (i64, String, String, String, String) = conn
            .query_row(
                "SELECT id, text, prompt, model_name, target FROM transcription_versions
                 WHERE history_entry_id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("read preserved version");
        assert_eq!(
            stored,
            (
                41,
                "comparison output".into(),
                "comparison prompt".into(),
                "model".into(),
                "post_processed".into()
            )
        );
        let tab: (String, i64, bool, i64, i64) = conn
            .query_row(
                "SELECT content, history_entry_id, auto_labeled, created_at, updated_at
                 FROM document_tabs WHERE id = 'tab'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("read preserved document");
        assert_eq!(tab, ("unsaved document content".into(), id, true, 100, 102));
    }

    #[test]
    fn fresh_database_reopens_with_metadata_documents_and_foreign_keys() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("history.db");
        let mut conn = HistoryManager::open_connection(&path).expect("open database");
        HistoryManager::apply_migrations(&mut conn).expect("migrate fresh database");
        let id = seed_linked_history(&conn);
        conn.execute(
            "UPDATE transcription_history SET language = 'de', language_source = 'detected',
                 source_name = 'meeting.mp3' WHERE id = ?1",
            [id],
        )
        .expect("set metadata");
        drop(conn);

        let mut conn = HistoryManager::open_connection(&path).expect("reopen database");
        HistoryManager::apply_migrations(&mut conn).expect("reopen migrations");
        assert_eq!(version(&conn), 12);
        assert_linked_history(&conn, id);
        let history = entry(&conn, id);
        assert_eq!(history.source_name.as_deref(), Some("meeting.mp3"));
        assert_eq!(history.language.as_deref(), Some("de"));
        assert_eq!(history.language_source, Some(LanguageSource::Detected));
        conn.execute("DELETE FROM transcription_history WHERE id = ?1", [id])
            .expect("delete parent");
        let versions: i64 = conn
            .query_row("SELECT COUNT(*) FROM transcription_versions", [], |row| {
                row.get(0)
            })
            .expect("count versions");
        assert_eq!(versions, 0);
        assert!(conn.execute(
            "INSERT INTO transcription_versions (history_entry_id, text, timestamp) VALUES (?1, 'orphan', 103)",
            [id],
        ).is_err());
    }

    #[test]
    fn stable_four_keeps_import_metadata_and_saved_flags() {
        let mut conn = Connection::open_in_memory().expect("open database");
        Migrations::new(MIGRATIONS[..4].to_vec())
            .to_latest(&mut conn)
            .expect("stable schema");
        conn.execute_batch(
            "ALTER TABLE transcription_history ADD COLUMN source_name TEXT;
             ALTER TABLE transcription_history ADD COLUMN language TEXT;
             ALTER TABLE transcription_history ADD COLUMN language_source TEXT;",
        )
        .expect("upstream additive metadata");
        let id = insert_entry(&conn, 100, "hallo");
        conn.execute(
            "UPDATE transcription_history SET saved = 1, post_process_requested = 1,
                 source_name = 'interview.ogg', language = 'de', language_source = 'detected'
             WHERE id = ?1",
            [id],
        )
        .expect("set stable entry");
        for _ in 0..2 {
            HistoryManager::apply_migrations(&mut conn).expect("upgrade stable database");
        }
        let history = entry(&conn, id);
        assert!(history.saved);
        assert!(history.post_process_requested);
        assert_eq!(history.transcription_text, "hallo");
        assert_eq!(history.source, "voice");
        assert_eq!(history.source_name.as_deref(), Some("interview.ogg"));
        assert_eq!(history.language.as_deref(), Some("de"));
        assert_eq!(history.language_source, Some(LanguageSource::Detected));
        assert!(HistoryManager::table_exists(&conn, "document_tabs").unwrap());
        assert_eq!(version(&conn), 12);
    }

    #[test]
    fn insiders_twelve_preserves_versions_and_linked_tabs() {
        let mut conn = Connection::open_in_memory().expect("open database");
        Migrations::new(MIGRATIONS.to_vec())
            .to_latest(&mut conn)
            .expect("insiders schema");
        let id = seed_linked_history(&conn);
        for _ in 0..2 {
            HistoryManager::apply_migrations(&mut conn).expect("upgrade insiders");
            assert_linked_history(&conn, id);
        }
        assert_eq!(version(&conn), 12);
        assert!(entry(&conn, id).language.is_none());
    }

    #[test]
    fn legacy_and_incorrectly_stamped_schemas_create_missing_tabs() {
        for stamped_version in [8, 12] {
            let mut conn = Connection::open_in_memory().expect("open database");
            // The old insiders sequence had no post_process_requested migration.
            let legacy: Vec<M> = MIGRATIONS[..9]
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != 3)
                .map(|(_, migration)| migration.clone())
                .collect();
            Migrations::new(legacy)
                .to_latest(&mut conn)
                .expect("legacy schema");
            let id = insert_entry(&conn, 100, "legacy original");
            conn.execute(
                "INSERT INTO transcription_versions
                 (history_entry_id, text, prompt, model_name, target, timestamp)
                 VALUES (?1, 'legacy result', 'prompt', 'model', 'post_processed', 101)",
                [id],
            )
            .expect("legacy version");
            conn.pragma_update(None, "user_version", stamped_version)
                .expect("legacy version marker");
            for _ in 0..2 {
                HistoryManager::apply_migrations(&mut conn).expect("repair and reopen legacy");
                assert_eq!(entry(&conn, id).transcription_text, "legacy original");
                assert_eq!(entry(&conn, id).version_count, 1);
                assert!(!entry(&conn, id).post_process_requested);
                assert!(
                    HistoryManager::column_exists(&conn, "document_tabs", "history_entry_id")
                        .unwrap()
                );
                assert!(
                    HistoryManager::column_exists(&conn, "document_tabs", "auto_labeled").unwrap()
                );
                assert_eq!(version(&conn), 12);
            }
        }
    }

    #[test]
    fn old_sqlx_tracking_and_newer_additive_schemas_remain_readable() {
        let mut conn = Connection::open_in_memory().expect("open database");
        Migrations::new(MIGRATIONS[..4].to_vec())
            .to_latest(&mut conn)
            .expect("stable schema");
        let id = insert_entry(&conn, 100, "preserved");
        conn.execute_batch(
            "CREATE TABLE _sqlx_migrations (version INTEGER, success BOOLEAN);
             INSERT INTO _sqlx_migrations VALUES (4, 1);
             PRAGMA user_version = 0;",
        )
        .expect("old migration tracking");
        HistoryManager::apply_migrations(&mut conn).expect("convert tracking");
        assert_eq!(entry(&conn, id).transcription_text, "preserved");
        conn.execute_batch(
            "ALTER TABLE transcription_history ADD COLUMN future_metadata TEXT;
             PRAGMA user_version = 15;",
        )
        .expect("newer additive schema");
        HistoryManager::apply_migrations(&mut conn).expect("open newer database");
        assert_eq!(version(&conn), 15);
        assert_eq!(entry(&conn, id).transcription_text, "preserved");
    }

    #[test]
    fn first_raw_edit_and_version_restore_keep_the_original() {
        let mut conn = setup_conn();
        let id = insert_entry(&conn, 100, "original words");
        HistoryManager::update_entry_text_with_conn(&mut conn, id, "transcription", "first edit")
            .expect("first raw edit");
        HistoryManager::update_entry_text_with_conn(&mut conn, id, "transcription", "second edit")
            .expect("second raw edit");
        HistoryManager::save_version_with_conn(
            &mut conn,
            id,
            "enhanced",
            "prompt",
            Some("model"),
            true,
        )
        .expect("enhance");
        HistoryManager::restore_version_with_conn(&conn, id, Some(1)).expect("restore first edit");
        assert_eq!(entry(&conn, id).transcription_text, "first edit");
        HistoryManager::restore_version_with_conn(&conn, id, None).expect("restore original");
        let history = entry(&conn, id);
        assert_eq!(history.transcription_text, "original words");
        assert!(history.post_processed_text.is_none());
        assert!(history.post_process_prompt.is_none());
        assert_eq!(history.version_count, 3);
        HistoryManager::update_entry_text_with_conn(&mut conn, id, "transcription", "third edit")
            .expect("edit after restore");
        HistoryManager::restore_version_with_conn(&conn, id, None).expect("restore again");
        assert_eq!(entry(&conn, id).transcription_text, "original words");
    }

    #[test]
    fn comparisons_do_not_replace_active_text_and_failed_edits_leave_no_versions() {
        let mut conn = setup_conn();
        let id = insert_entry(&conn, 100, "raw");
        HistoryManager::save_version_with_conn(&mut conn, id, "active", "primary", Some("a"), true)
            .expect("save primary result");
        HistoryManager::save_version_with_conn(
            &mut conn,
            id,
            "alternate",
            "comparison",
            Some("b"),
            false,
        )
        .expect("save comparison result");
        let history = entry(&conn, id);
        assert_eq!(history.post_processed_text.as_deref(), Some("active"));
        assert_eq!(history.post_process_prompt.as_deref(), Some("primary"));
        assert_eq!(history.version_count, 2);
        assert!(
            HistoryManager::update_entry_text_with_conn(&mut conn, id, "invalid", "bad").is_err()
        );
        assert!(HistoryManager::update_entry_text_with_conn(
            &mut conn,
            999,
            "transcription",
            "bad"
        )
        .is_err());
        assert!(HistoryManager::save_version_with_conn(
            &mut conn, 999, "bad", "prompt", None, true
        )
        .is_err());
        assert_eq!(entry(&conn, id).version_count, 2);
        assert!(HistoryManager::restore_version_with_conn(&conn, 999, Some(1)).is_err());
        assert_eq!(
            entry(&conn, id).post_processed_text.as_deref(),
            Some("active")
        );
    }

    #[test]
    fn retention_and_last_transcript_only_use_unsaved_dictations() {
        let conn = setup_conn();
        assert!(HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .unwrap()
            .is_none());
        let oldest = insert_entry(&conn, 100, "old dictation");
        let newest = insert_entry(&conn, 200, "latest dictation");
        let text = insert_entry(&conn, 300, "text document");
        conn.execute(
            "UPDATE transcription_history SET source = 'text' WHERE id = ?1",
            [text],
        )
        .unwrap();
        let file = insert_entry(&conn, 400, "imported file");
        conn.execute(
            "UPDATE transcription_history SET source_name = 'talk.mp3' WHERE id = ?1",
            [file],
        )
        .unwrap();
        let saved = insert_entry(&conn, 50, "saved dictation");
        conn.execute(
            "UPDATE transcription_history SET saved = 1 WHERE id = ?1",
            [saved],
        )
        .unwrap();
        insert_entry(&conn, 500, "");

        let latest = HistoryManager::get_latest_completed_entry_with_conn(&conn)
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, newest);
        let count_ids: Vec<i64> = HistoryManager::retention_entries(&conn, 1, None)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(count_ids, vec![newest, oldest]);
        let time_ids: Vec<i64> = HistoryManager::retention_entries(&conn, 0, Some(250))
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(time_ids, vec![newest, oldest]);
        for id in time_ids {
            conn.execute("DELETE FROM transcription_history WHERE id = ?1", [id])
                .unwrap();
        }
        for id in [text, file, saved] {
            assert!(HistoryManager::get_entry_by_id_with_conn(&conn, id)
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn source_pagination_keeps_cursor_and_metadata() {
        let conn = setup_conn();
        let first = insert_entry(&conn, 100, "first");
        let text = insert_entry(&conn, 200, "text");
        conn.execute(
            "UPDATE transcription_history SET source = 'text' WHERE id = ?1",
            [text],
        )
        .unwrap();
        let last = insert_entry(&conn, 300, "last");
        conn.execute(
            "UPDATE transcription_history SET language = 'de', language_source = 'future' WHERE id = ?1",
            [last],
        ).unwrap();
        let page =
            HistoryManager::get_history_entries_with_conn(&conn, Some("voice"), None, Some(1))
                .unwrap();
        assert!(page.has_more);
        assert_eq!(page.entries[0].id, last);
        assert_eq!(page.entries[0].language.as_deref(), Some("de"));
        assert_eq!(page.entries[0].language_source, None);
        let next = HistoryManager::get_history_entries_with_conn(
            &conn,
            Some("voice"),
            Some(last),
            Some(1),
        )
        .unwrap();
        assert!(!next.has_more);
        assert_eq!(next.entries[0].id, first);
        let unlimited =
            HistoryManager::get_history_entries_with_conn(&conn, None, Some(last), None).unwrap();
        assert_eq!(
            unlimited
                .entries
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![text, first]
        );
    }

    #[test]
    fn file_completion_and_retry_preserve_original_metadata_versions_and_tabs() {
        let mut conn = setup_conn();
        let id = seed_linked_history(&conn);
        conn.execute(
            "UPDATE transcription_history SET transcription_text = '', source = 'voice',
                 source_name = 'talk.ogg' WHERE id = ?1",
            [id],
        )
        .unwrap();
        let completed = HistoryManager::update_transcription_with_conn(
            &conn,
            id,
            "first transcription",
            None,
            None,
            Some(LanguageDecision {
                language: Some("de".to_string()),
                source: LanguageSource::Detected,
            }),
        )
        .expect("complete imported file");
        assert_eq!(completed.source_name.as_deref(), Some("talk.ogg"));
        assert_eq!(completed.language_source, Some(LanguageSource::Detected));
        assert_eq!(completed.language.as_deref(), Some("de"));
        assert_eq!(completed.version_count, 1);
        HistoryManager::update_entry_text_with_conn(&mut conn, id, "transcription", "corrected")
            .expect("correct imported transcript");
        HistoryManager::update_transcription_with_conn(
            &conn,
            id,
            "retried",
            Some("enhanced"),
            Some("prompt"),
            None,
        )
        .expect("retry imported file");
        HistoryManager::restore_version_with_conn(&conn, id, None)
            .expect("restore first transcript");
        let restored = HistoryManager::get_latest_entry_with_conn(&conn)
            .unwrap()
            .unwrap();
        assert_eq!(restored.transcription_text, "first transcription");
        assert_eq!(restored.source_name.as_deref(), Some("talk.ogg"));
        assert!(restored.saved);
        assert_eq!(restored.version_count, 2);
        let tab: (String, i64) = conn
            .query_row(
                "SELECT content, history_entry_id FROM document_tabs WHERE id = 'tab'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(tab, ("unsaved document content".to_string(), id));
    }
}
