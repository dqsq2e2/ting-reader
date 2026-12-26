//! Portable catalog snapshots. Only application data is copied into the local schema.
use super::DatabaseManager;
use crate::core::app::error::{InputErrorKind, Result, TingError};
use rusqlite::{Connection, OpenFlags, params_from_iter};
use std::path::{Path, PathBuf};

// Preserve account IDs so access rules, listening history and progress stay linked.
// Tasks, webhooks and machine settings must never be replayed from a backup.
const TABLES: &[&str] = &[
    "users",
    "libraries",
    "books",
    "chapters",
    "series",
    "series_books",
    "user_library_access",
    "user_book_access",
    "user_settings",
    "favorites",
    "progress",
    "playlists",
    "playlist_books",
    "playlist_items",
    "bookmarks",
    "book_read_marks",
    "listening_events",
    "listening_totals",
    "library_scan_state",
];

fn invalid() -> TingError {
    TingError::invalid_request(
        InputErrorKind::InvalidFormat,
        "backup.validate",
        "Invalid or incompatible Ting Reader database backup".into(),
    )
}

fn validate(source: &Connection, current: &Connection) -> Result<()> {
    source.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let version = |db: &Connection| {
        db.query_row("SELECT max(version) FROM schema_migrations", [], |row| {
            row.get::<_, i64>(0)
        })
    };
    if source.query_row("PRAGMA quick_check(1)", [], |r| r.get::<_, String>(0))? != "ok"
        || version(source)? != version(current)?
        || source.prepare("PRAGMA foreign_key_check")?.exists([])?
        || !source
            .prepare("SELECT 1 FROM users WHERE role='admin' AND length(password_hash)>0")?
            .exists([])?
    {
        return Err(invalid());
    }
    for table in TABLES {
        let sql = format!("SELECT * FROM {table} LIMIT 0");
        if !source
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?")?
            .exists([table])?
            || source.prepare(&sql)?.column_names() != current.prepare(&sql)?.column_names()
        {
            return Err(invalid());
        }
    }
    Ok(())
}

impl DatabaseManager {
    /// Do not export local signing keys, webhook secrets or queued task inputs.
    pub(crate) fn export_catalog(&self) -> Result<tempfile::NamedTempFile> {
        let dir = self.db_path().parent().unwrap_or(Path::new("."));
        let file = tempfile::NamedTempFile::new_in(dir)?;
        self.backup(file.path())?;
        let db = Connection::open(file.path())?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA secure_delete=ON;
            DELETE FROM system_settings; DELETE FROM notification_webhooks; DELETE FROM tasks;
            VACUUM;",
        )?;
        Ok(file)
    }

    pub(crate) fn pending_backup(&self) -> PathBuf {
        let mut path = self.db_path().as_os_str().to_owned();
        path.push(".restore-pending");
        path.into()
    }

    pub(crate) fn has_pending_backup(&self) -> Result<bool> {
        Ok(self.pending_backup().try_exists()?)
    }

    fn open_backup(&self, file: &Path) -> Result<Connection> {
        // Uploaded snapshots are closed, standalone files. An immutable reader
        // does not create -wal/-shm files beside the temporary upload.
        let mut uri =
            url::Url::from_file_path(std::path::absolute(file)?).map_err(|_| invalid())?;
        uri.set_query(Some("immutable=1"));
        let db = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?;
        let current = self.get_connection()?;
        validate(&db, &current).map_err(|_| invalid())?;
        Ok(db)
    }

    pub(crate) fn stage_restore(&self, file: tempfile::TempPath) -> Result<()> {
        self.open_backup(&file).map_err(|_| invalid())?;
        file.persist_noclobber(self.pending_backup())
            .map_err(|err| {
                if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                    TingError::invalid_request(
                        InputErrorKind::Conflict,
                        "backup.stage",
                        "A restore is already pending".into(),
                    )
                } else {
                    err.error.into()
                }
            })?;
        Ok(())
    }

    /// Called before workers, watchers and the HTTP service start. Claim once, even
    /// after a crash, so a later restart cannot silently roll back new progress.
    pub fn restore_pending(&self) -> Result<Option<PathBuf>> {
        let pending = self.pending_backup();
        if !pending.try_exists()? {
            return Ok(None);
        }
        let id = uuid::Uuid::new_v4();
        let claimed = pending.with_extension(format!("restore-{id}"));
        std::fs::rename(&pending, &claimed)?;
        let source = self.open_backup(&claimed)?;
        let rollback = pending.with_extension(format!("before-restore-{id}.sqlite"));
        tempfile::NamedTempFile::new_in(rollback.parent().unwrap_or(Path::new(".")))?
            .persist_noclobber(&rollback)
            .map_err(|e| e.error)?;
        self.backup(&rollback)?;
        let mut connection = self.get_connection()?;
        let tx = connection.transaction()?;
        tx.execute_batch("PRAGMA defer_foreign_keys=ON; DELETE FROM tasks;")?;
        for table in TABLES.iter().rev() {
            tx.execute(&format!("DELETE FROM {table}"), [])?;
        }
        for table in TABLES {
            let mut select = source.prepare(&format!("SELECT * FROM {table}"))?;
            let columns = select.column_count();
            let placeholders = vec!["?"; columns].join(",");
            let mut insert = tx.prepare(&format!("INSERT INTO {table} VALUES ({placeholders})"))?;
            let mut rows = select.query([])?;
            while let Some(row) = rows.next()? {
                let values = (0..columns)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                insert.execute(params_from_iter(values))?;
            }
        }
        tx.commit()?;
        drop(source);
        std::fs::remove_file(claimed)?;
        Ok(Some(rollback))
    }
}
