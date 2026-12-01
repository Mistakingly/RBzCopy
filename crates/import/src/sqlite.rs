//! Opens other browsers' SQLite databases through a private copy, so their
//! files are never changed and can usually be read while they run.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use rusqlite::Connection;

/// A temporary folder, deleted (with the copies in it) when dropped.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new() -> std::io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "rbz-import-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug)]
pub enum OpenError {
    Missing,
    /// The browser holds the file open and won't share it; it has to be
    /// closed first.
    InUse,
    Other(String),
}

/// Copies the database at `src` (and its write-ahead log, which holds the
/// latest changes while the browser runs) into `tmp` and opens the copy.
pub fn open_copy(src: &Path, tmp: &TempDir) -> Result<Connection, OpenError> {
    if !src.is_file() {
        return Err(OpenError::Missing);
    }
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "db".into());
    // Several profiles' files with the same name can share one TempDir.
    let mut dest = tmp.path().join(&name);
    let mut n = 1;
    while dest.exists() {
        dest = tmp.path().join(format!("{n}-{name}"));
        n += 1;
    }
    std::fs::copy(src, &dest).map_err(|err| {
        // 32: sharing violation, 33: lock violation (Windows).
        if matches!(err.raw_os_error(), Some(32 | 33)) {
            OpenError::InUse
        } else {
            OpenError::Other(err.to_string())
        }
    })?;
    for suffix in ["-wal", "-journal"] {
        let side = PathBuf::from(format!("{}{suffix}", src.display()));
        if side.is_file() {
            let _ = std::fs::copy(&side, format!("{}{suffix}", dest.display()));
        }
    }
    let db = Connection::open(&dest).map_err(|e| OpenError::Other(e.to_string()))?;
    // A copy taken mid-write can be slightly inconsistent; don't let that
    // stop the rest of the import.
    let _ = db.pragma_update(None, "query_only", true);
    Ok(db)
}

/// Whether `table` has a column called `column`.
pub fn has_column(db: &Connection, table: &str, column: &str) -> bool {
    db.prepare(&format!("SELECT * FROM {table} LIMIT 0"))
        .map(|s| s.column_names().contains(&column))
        .unwrap_or(false)
}
