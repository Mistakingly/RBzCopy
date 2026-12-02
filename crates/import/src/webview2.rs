//! Saves imported passwords into a WebView2 profile, so that WebView2's own
//! password manager fills them in on sign-in pages.
//!
//! WebView2 keeps its password database ("Login Data") locked while any of
//! its webviews run, so imported passwords wait in a small file, encrypted
//! with DPAPI for the Windows user, and are written in the next time the
//! browser starts, before it creates a webview.

use std::path::Path;

use base64::Engine as _;
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::Login;
use crate::chromium::{encrypt_v10, from_unix};

/// Adds `logins` to the waiting file at `pending`. Returns how many wait.
pub fn stage_logins(pending: &Path, logins: &[Login]) -> Result<usize, String> {
    let mut all = read_pending(pending).unwrap_or_default();
    for login in logins {
        if !all.contains(login) {
            all.push(login.clone());
        }
    }
    let list: Vec<Value> = all
        .iter()
        .map(|l| {
            json!({
                "origin": l.origin, "url": l.url, "action": l.action,
                "username_field": l.username_field, "password_field": l.password_field,
                "username": l.username, "password": l.password, "created": l.created,
            })
        })
        .collect();
    let plain = serde_json::to_vec(&list).map_err(|e| e.to_string())?;
    let sealed = crate::dpapi::protect(&plain).ok_or("Windows could not encrypt them")?;
    if let Some(dir) = pending.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(pending, sealed).map_err(|e| e.to_string())?;
    Ok(all.len())
}

/// How many passwords wait to be saved.
pub fn pending_count(pending: &Path) -> usize {
    read_pending(pending).map_or(0, |l| l.len())
}

fn read_pending(pending: &Path) -> Option<Vec<Login>> {
    let sealed = std::fs::read(pending).ok()?;
    let plain = crate::dpapi::unprotect(&sealed)?;
    let list: Vec<Value> = serde_json::from_slice(&plain).ok()?;
    Some(
        list.iter()
            .map(|v| {
                let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                Login {
                    origin: s("origin"),
                    url: s("url"),
                    action: s("action"),
                    username_field: s("username_field"),
                    password_field: s("password_field"),
                    username: s("username"),
                    password: s("password"),
                    created: v.get("created").and_then(Value::as_u64).unwrap_or(0),
                }
            })
            .collect(),
    )
}

/// Saves the waiting passwords into the WebView2 profile at `user_data`
/// (the folder with "Local State" in it, usually `...\EBWebView`), then
/// deletes the waiting file. Call before any webview is created. Returns
/// how many were added (ones already saved are skipped); an error leaves
/// them waiting for the next start.
pub fn apply_pending(pending: &Path, user_data: &Path) -> Result<usize, String> {
    if !pending.exists() {
        return Ok(0);
    }
    let Some(logins) = read_pending(pending) else {
        // Sealed for another Windows user, or damaged: nothing to recover.
        let _ = std::fs::remove_file(pending);
        return Err("the saved import could not be read".into());
    };
    let added = save_logins(user_data, &logins)?;
    let _ = std::fs::remove_file(pending);
    Ok(added)
}

/// Writes `logins` into the profile's password database.
pub fn save_logins(user_data: &Path, logins: &[Login]) -> Result<usize, String> {
    let path = user_data.join("Default").join("Login Data");
    if !path.is_file() {
        return Err("the browser profile isn't set up yet".into());
    }
    let key = profile_key(user_data)?;
    let db = Connection::open(&path).map_err(|e| e.to_string())?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let columns = columns(&db).map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());

    let tx = db.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut added = 0;
    for login in logins {
        let realm = format!("{}/", login.origin);
        let exists: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM logins WHERE signon_realm = ?1 AND username_value = ?2",
                [&realm, &login.username],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if exists > 0 {
            continue;
        }
        let secret = encrypt_v10(&key, login.password.as_bytes()).ok_or("encryption failed")?;
        let created = from_unix(if login.created > 0 {
            login.created
        } else {
            now
        });
        let page = if login.url.is_empty() {
            realm.clone()
        } else {
            login
                .url
                .split(['?', '#'])
                .next()
                .unwrap_or(&login.url)
                .to_string()
        };
        let mut names = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        for column in &columns {
            use rusqlite::types::Value as V;
            let text = |s: &str| V::Text(s.to_string());
            let value = match column.name.as_str() {
                "origin_url" => text(&page),
                "action_url" => text(&login.action),
                "username_element" => text(&login.username_field),
                "username_value" => text(&login.username),
                "password_element" => text(&login.password_field),
                "password_value" => V::Blob(secret.clone()),
                "signon_realm" => text(&realm),
                "date_created" | "date_password_modified" => V::Integer(created),
                "id" => continue,
                _ if column.required => column.zero(),
                _ => continue,
            };
            names.push(format!("\"{}\"", column.name));
            values.push(value);
        }
        let marks = vec!["?"; names.len()].join(", ");
        let sql = format!(
            "INSERT OR IGNORE INTO logins ({}) VALUES ({marks})",
            names.join(", ")
        );
        added += tx
            .execute(&sql, rusqlite::params_from_iter(values))
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(added)
}

/// The passwords saved in the WebView2 profile at `user_data`.
pub fn saved_logins(user_data: &Path) -> Result<Vec<Login>, String> {
    let key = crate::chromium::master_key(user_data)?;
    let db = Connection::open_with_flags(
        user_data.join("Default").join("Login Data"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| e.to_string())?;
    crate::chromium::read_logins(&db, Some(&key))
        .map(|(logins, _)| logins)
        .map_err(|e| e.to_string())
}

struct Column {
    name: String,
    kind: String,
    /// NOT NULL without a default, so a value must be given.
    required: bool,
}

impl Column {
    fn zero(&self) -> rusqlite::types::Value {
        use rusqlite::types::Value as V;
        let kind = self.kind.to_ascii_uppercase();
        if kind.contains("INT") {
            V::Integer(0)
        } else if kind.contains("BLOB") {
            V::Blob(Vec::new())
        } else {
            V::Text(String::new())
        }
    }
}

fn columns(db: &Connection) -> rusqlite::Result<Vec<Column>> {
    let mut statement = db.prepare("PRAGMA table_info(logins)")?;
    let rows = statement.query_map([], |row| {
        let not_null: bool = row.get(3)?;
        let default: Option<String> = row.get(4)?;
        let primary: i64 = row.get(5)?;
        Ok(Column {
            name: row.get(1)?,
            kind: row.get(2)?,
            required: not_null && default.is_none() && primary == 0,
        })
    })?;
    rows.collect()
}

/// The profile's password key from its Local State, made and saved there
/// first if the profile has none yet.
fn profile_key(user_data: &Path) -> Result<Vec<u8>, String> {
    if let Ok(key) = crate::chromium::master_key(user_data) {
        return Ok(key);
    }
    let path = user_data.join("Local State");
    let mut state: Value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("Local State: {e}"))?,
        Err(_) => json!({}),
    };
    if state.pointer("/os_crypt/encrypted_key").is_some() {
        return Err("Windows would not unlock the browser's key".into());
    }
    let mut key = vec![0u8; 32];
    getrandom::getrandom(&mut key).map_err(|e| e.to_string())?;
    let sealed = crate::dpapi::protect(&key).ok_or("Windows could not encrypt the key")?;
    let encoded =
        base64::engine::general_purpose::STANDARD.encode([&b"DPAPI"[..], &sealed].concat());
    let object = state
        .as_object_mut()
        .ok_or("Local State is not an object")?;
    let os_crypt = object.entry("os_crypt").or_insert_with(|| json!({}));
    os_crypt
        .as_object_mut()
        .ok_or("Local State os_crypt is not an object")?
        .insert("encrypted_key".into(), Value::String(encoded));
    std::fs::write(
        &path,
        serde_json::to_string(&state).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlite::TempDir;

    fn login(user: &str) -> Login {
        Login {
            origin: "https://site.example".into(),
            url: "https://site.example/login?next=/".into(),
            action: String::new(),
            username_field: "email".into(),
            password_field: "pass".into(),
            username: user.into(),
            password: SECRET.into(),
            created: 1_700_000_000,
        }
    }

    /// A Login Data table shaped like Chromium's (with its NOT NULL columns
    /// and unique key), to check the insert fills what it must.
    const SCHEMA: &str = "CREATE TABLE logins (origin_url VARCHAR NOT NULL, action_url VARCHAR,
        username_element VARCHAR, username_value VARCHAR, password_element VARCHAR,
        password_value BLOB, submit_element VARCHAR, signon_realm VARCHAR NOT NULL,
        date_created INTEGER NOT NULL, blacklisted_by_user INTEGER NOT NULL,
        scheme INTEGER NOT NULL, password_type INTEGER, times_used INTEGER, form_data BLOB,
        display_name VARCHAR, icon_url VARCHAR, federation_url VARCHAR, skip_zero_click INTEGER,
        generation_upload_status INTEGER, possible_username_pairs BLOB,
        id INTEGER PRIMARY KEY AUTOINCREMENT, date_last_used INTEGER NOT NULL DEFAULT 0,
        moving_blocked_for BLOB, date_password_modified INTEGER NOT NULL DEFAULT 0,
        sender_email VARCHAR, sender_name VARCHAR, date_received INTEGER,
        sharing_notification_displayed INTEGER NOT NULL DEFAULT 0, keychain_identifier BLOB,
        sender_profile_image_url VARCHAR, date_last_filled INTEGER NOT NULL DEFAULT 0,
        actor_login_approved INTEGER NOT NULL DEFAULT 0,
        UNIQUE (origin_url, username_element, username_value, password_element, signon_realm));";

    const SECRET: &str = "not-on-disk-in-plain-text";

    #[test]
    fn stages_and_saves_logins() {
        let tmp = TempDir::new().unwrap();
        let user_data = tmp.path().join("EBWebView");
        std::fs::create_dir_all(user_data.join("Default")).unwrap();
        std::fs::write(user_data.join("Local State"), r#"{"browser":{"x":1}}"#).unwrap();
        let db_path = user_data.join("Default").join("Login Data");
        Connection::open(&db_path)
            .unwrap()
            .execute_batch(SCHEMA)
            .unwrap();

        let pending = tmp.path().join("pending-logins.bin");
        assert_eq!(stage_logins(&pending, &[login("anna")]).unwrap(), 1);
        assert_eq!(
            stage_logins(&pending, &[login("anna"), login("bo")]).unwrap(),
            2
        );
        assert_eq!(pending_count(&pending), 2);
        // The password is encrypted on disk. (A two-letter password could
        // turn up in random ciphertext by chance; this one can't.)
        assert!(
            !std::fs::read(&pending)
                .unwrap()
                .windows(SECRET.len())
                .any(|w| w == SECRET.as_bytes())
        );

        assert_eq!(apply_pending(&pending, &user_data).unwrap(), 2);
        assert!(!pending.exists());
        // Saving again adds nothing.
        assert_eq!(save_logins(&user_data, &[login("anna")]).unwrap(), 0);

        // The key now in Local State decrypts what was written, the way
        // WebView2 will read it.
        let key = crate::chromium::master_key(&user_data).unwrap();
        let db = Connection::open(&db_path).unwrap();
        let (logins, locked) = crate::chromium::read_logins(&db, Some(&key)).unwrap();
        assert_eq!(locked, 0);
        assert_eq!(logins.len(), 2);
        assert_eq!(logins[0].url, "https://site.example/login");
        assert_eq!(logins[0].password, SECRET);
        let realm: String = db
            .query_row("SELECT signon_realm FROM logins LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(realm, "https://site.example/");
        let state = std::fs::read_to_string(user_data.join("Local State")).unwrap();
        assert!(state.contains("\"browser\""));
    }
}
