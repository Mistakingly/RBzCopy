//! Chrome, Edge, Opera, Brave and Vivaldi.
//!
//! On Windows their saved passwords and cookies are encrypted with AES-GCM
//! ("v10" values) under a key kept in "Local State", itself encrypted with
//! DPAPI for the Windows user. Since Chrome 127, Chrome also uses
//! "app-bound" encryption ("v20" values), which only Chrome's own elevated
//! service can undo; those are counted and reported instead.

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use rusqlite::Connection;

use crate::sqlite::{OpenError, TempDir, open_copy};
use crate::{Bookmark, Choice, Cookie, Imported, Login, Profile, SameSite, Visit, is_web};

/// Seconds between 1601-01-01 (Chromium's epoch) and 1970-01-01.
const EPOCH_GAP: i64 = 11_644_473_600;

/// Chromium time (microseconds since 1601) to Unix seconds.
pub(crate) fn to_unix(time: i64) -> u64 {
    u64::try_from(time / 1_000_000 - EPOCH_GAP).unwrap_or(0)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn from_unix(secs: u64) -> i64 {
    (i64::try_from(secs).unwrap_or(0) + EPOCH_GAP) * 1_000_000
}

pub(crate) fn import(profile: &Profile, choice: Choice, tmp: &TempDir, out: &mut Imported) {
    let name = &profile.browser;
    if choice.history {
        match open_copy(&profile.dir.join("History"), tmp) {
            Ok(db) => match read_history(&db) {
                Ok(visits) => out.history = visits,
                Err(err) => out.problems.push(format!("{name} history: {err}")),
            },
            Err(OpenError::Missing) => {}
            Err(err) => out.problems.push(open_problem(name, "history", err)),
        }
    }
    if choice.bookmarks
        && let Ok(text) = std::fs::read_to_string(profile.dir.join("Bookmarks"))
    {
        match serde_json::from_str(&text) {
            Ok(json) => out.bookmarks = read_bookmarks(&json),
            Err(err) => out.problems.push(format!("{name} bookmarks: {err}")),
        }
    }
    let has = |file: &str| profile.dir.join(file).is_file();
    let wanted = (choice.passwords && (has("Login Data") || has("Login Data For Account")))
        || (choice.cookies && (has("Network/Cookies") || has("Cookies")));
    if !wanted {
        return;
    }
    let key = match master_key(&profile.root) {
        Ok(key) => Some(key),
        Err(err) => {
            out.problems
                .push(format!("{name} passwords and cookies can't be read: {err}"));
            return;
        }
    };
    let key = key.as_deref();
    if choice.passwords {
        let mut locked = 0;
        for file in ["Login Data", "Login Data For Account"] {
            match open_copy(&profile.dir.join(file), tmp) {
                Ok(db) => match read_logins(&db, key) {
                    Ok((logins, n)) => {
                        locked += n;
                        for login in logins {
                            if !out.logins.contains(&login) {
                                out.logins.push(login);
                            }
                        }
                    }
                    Err(err) => out.problems.push(format!("{name} passwords: {err}")),
                },
                Err(OpenError::Missing) => {}
                Err(err) => out.problems.push(open_problem(name, "passwords", err)),
            }
        }
        if locked > 0 {
            out.problems.push(format!(
                "{locked} {name} passwords are locked to {name} by its app-bound encryption. \
                 Export them from {name}'s password settings as a CSV file, then use \
                 \"Import passwords from a CSV file\"."
            ));
        }
    }
    if choice.cookies {
        let network = profile.dir.join("Network").join("Cookies");
        let path = if network.is_file() {
            network
        } else {
            profile.dir.join("Cookies")
        };
        match open_copy(&path, tmp) {
            Ok(db) => match read_cookies(&db, key) {
                Ok((cookies, locked)) => {
                    out.cookies = cookies;
                    if locked > 0 {
                        out.problems.push(format!(
                            "{locked} {name} cookies are locked to {name} by its app-bound \
                             encryption, so you'll have to sign in to those sites again."
                        ));
                    }
                }
                Err(err) => out.problems.push(format!("{name} cookies: {err}")),
            },
            Err(OpenError::Missing) => {}
            Err(err) => out
                .problems
                .push(open_problem(name, "cookies (sign-ins)", err)),
        }
    }
}

fn open_problem(browser: &str, what: &str, err: OpenError) -> String {
    match err {
        OpenError::InUse => format!(
            "{browser} is using its {what}. Close {browser} completely (check the system \
             tray too) and import again."
        ),
        OpenError::Missing => format!("{browser} has no {what}."),
        OpenError::Other(err) => format!("{browser} {what}: {err}"),
    }
}

pub(crate) fn read_history(db: &Connection) -> rusqlite::Result<Vec<Visit>> {
    let mut statement = db.prepare(
        "SELECT u.url, u.title, v.visit_time FROM visits v JOIN urls u ON u.id = v.url \
         ORDER BY v.visit_time DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Visit {
            url: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            time: to_unix(row.get(2)?),
        })
    })?;
    Ok(rows
        .flatten()
        .filter(|v| is_web(&v.url))
        .take(crate::MAX_VISITS)
        .collect())
}

/// Every bookmark in a Chromium "Bookmarks" file, bookmarks bar first,
/// without duplicates or trashed ones (Opera has a trash folder).
pub(crate) fn read_bookmarks(json: &serde_json::Value) -> Vec<Bookmark> {
    fn walk(node: &serde_json::Value, out: &mut Vec<Bookmark>) {
        let name = node.get("name").and_then(|n| n.as_str()).unwrap_or("");
        if name.eq_ignore_ascii_case("trash") {
            return;
        }
        match node.get("type").and_then(|t| t.as_str()) {
            Some("url") => {
                let url = node.get("url").and_then(|u| u.as_str()).unwrap_or("");
                if is_web(url) && !out.iter().any(|b| b.url == url) {
                    out.push(Bookmark {
                        url: url.to_string(),
                        title: name.to_string(),
                    });
                }
            }
            Some(_) => {
                for child in node
                    .get("children")
                    .and_then(|c| c.as_array())
                    .into_iter()
                    .flatten()
                {
                    walk(child, out);
                }
            }
            // Opera's "custom_root" is a plain object of folders (speed
            // dials, unsorted, trash).
            None => {
                for (key, child) in node.as_object().into_iter().flatten() {
                    if key != "trash" && child.is_object() {
                        walk(child, out);
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    let Some(roots) = json.get("roots").and_then(|r| r.as_object()) else {
        return out;
    };
    let first = ["bookmark_bar", "other", "synced"];
    let rest = roots.keys().filter(|k| !first.contains(&k.as_str()));
    for key in first.iter().copied().chain(rest.map(String::as_str)) {
        if key == "trash" {
            continue;
        }
        if let Some(root) = roots.get(key).filter(|r| r.is_object()) {
            walk(root, &mut out);
        }
    }
    out
}

/// The saved sign-ins, and how many were locked by app-bound encryption.
pub(crate) fn read_logins(
    db: &Connection,
    key: Option<&[u8]>,
) -> rusqlite::Result<(Vec<Login>, usize)> {
    let mut statement = db.prepare(
        "SELECT origin_url, action_url, username_element, username_value, password_element, \
         password_value, date_created FROM logins WHERE blacklisted_by_user = 0",
    )?;
    let rows = statement.query_map([], |row| {
        let text = |i| {
            row.get::<_, Option<String>>(i)
                .map(Option::unwrap_or_default)
        };
        Ok((
            text(0)?,
            text(1)?,
            text(2)?,
            text(3)?,
            text(4)?,
            row.get::<_, Option<Vec<u8>>>(5)?.unwrap_or_default(),
            row.get::<_, Option<i64>>(6)?.unwrap_or(0),
        ))
    })?;
    let mut logins = Vec::new();
    let mut locked = 0;
    for (url, action, user_field, username, pass_field, secret, created) in rows.flatten() {
        let Some(origin) = crate::origin_of(&url).filter(|_| is_web(&url)) else {
            continue;
        };
        let password = match decrypt(key, &secret) {
            Secret::Plain(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Secret::AppBound => {
                locked += 1;
                continue;
            }
            Secret::Failed => continue,
        };
        if password.is_empty() {
            continue;
        }
        logins.push(Login {
            origin,
            url,
            action,
            username_field: user_field,
            password_field: pass_field,
            username,
            password,
            created: to_unix(created),
        });
    }
    Ok((logins, locked))
}

/// The cookies, and how many were locked by app-bound encryption.
pub(crate) fn read_cookies(
    db: &Connection,
    key: Option<&[u8]>,
) -> rusqlite::Result<(Vec<Cookie>, usize)> {
    // From version 24, the decrypted value starts with a SHA-256 of the
    // cookie's host.
    let version: i64 = db
        .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
            r.get::<_, String>(0)
        })
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut statement = db.prepare(
        "SELECT host_key, name, value, encrypted_value, path, expires_utc, is_secure, \
         is_httponly, samesite, has_expires FROM cookies",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            row.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, bool>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, bool>(9)?,
        ))
    })?;
    let mut cookies = Vec::new();
    let mut locked = 0;
    for (
        domain,
        name,
        value,
        encrypted,
        path,
        expires,
        secure,
        http_only,
        same_site,
        has_expires,
    ) in rows.flatten()
    {
        let expires = (has_expires && expires > 0).then(|| to_unix(expires));
        if expires.is_some_and(|e| e <= now) {
            continue;
        }
        let value = if !value.is_empty() || encrypted.is_empty() {
            value
        } else {
            match decrypt(key, &encrypted) {
                Secret::Plain(mut bytes) => {
                    if version >= 24 && bytes.len() >= 32 {
                        bytes.drain(..32);
                    }
                    match String::from_utf8(bytes) {
                        Ok(value) => value,
                        Err(_) => continue,
                    }
                }
                Secret::AppBound => {
                    locked += 1;
                    continue;
                }
                Secret::Failed => continue,
            }
        };
        cookies.push(Cookie {
            name,
            value,
            domain,
            path,
            expires: expires.map(|e| e as f64),
            secure,
            http_only,
            same_site: match same_site {
                0 => SameSite::None,
                1 => SameSite::Lax,
                2 => SameSite::Strict,
                _ => SameSite::Unspecified,
            },
        });
    }
    Ok((cookies, locked))
}

pub(crate) enum Secret {
    Plain(Vec<u8>),
    /// Encrypted with Chrome's app-bound key, which only Chrome can use.
    AppBound,
    Failed,
}

pub(crate) fn decrypt(key: Option<&[u8]>, blob: &[u8]) -> Secret {
    if blob.starts_with(b"v20") {
        return Secret::AppBound;
    }
    if blob.starts_with(b"v10") || blob.starts_with(b"v11") {
        let Some(key) = key else {
            return Secret::Failed;
        };
        return decrypt_gcm(key, &blob[3..]).map_or(Secret::Failed, Secret::Plain);
    }
    // Values saved before Chrome 80 were encrypted with DPAPI directly.
    #[cfg(windows)]
    if !blob.is_empty() {
        return crate::dpapi::unprotect(blob).map_or(Secret::Failed, Secret::Plain);
    }
    Secret::Failed
}

/// `nonce (12 bytes) || ciphertext || tag`.
fn decrypt_gcm(key: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 12 + 16 {
        return None;
    }
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    cipher
        .decrypt(Nonce::from_slice(&data[..12]), &data[12..])
        .ok()
}

/// Encrypts `plain` the way Chromium does, as a "v10" value.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn encrypt_v10(key: &[u8], plain: &[u8]) -> Option<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let mut nonce = [0u8; 12];
    getrandom::getrandom(&mut nonce).ok()?;
    let sealed = cipher.encrypt(Nonce::from_slice(&nonce), plain).ok()?;
    Some([&b"v10"[..], &nonce, &sealed].concat())
}

/// The AES key for "v10" values, from `root`/Local State.
pub(crate) fn master_key(root: &Path) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        use base64::Engine as _;
        let text = std::fs::read_to_string(root.join("Local State"))
            .map_err(|_| "its Local State file is missing".to_string())?;
        let json: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("Local State: {e}"))?;
        let encoded = json
            .pointer("/os_crypt/encrypted_key")
            .and_then(|k| k.as_str())
            .ok_or("it has no saved key yet")?;
        let sealed = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| e.to_string())?;
        let sealed = sealed.strip_prefix(b"DPAPI").ok_or("unknown key format")?;
        crate::dpapi::unprotect(sealed).ok_or_else(|| "Windows would not unlock its key".into())
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err("this is only supported on Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_times() {
        // 2023-11-14T22:13:20Z
        assert_eq!(to_unix(13_343_946_800_000_000), 1_699_473_200);
        assert_eq!(to_unix(from_unix(1_700_000_000)), 1_700_000_000);
        assert_eq!(to_unix(0), 0);
    }

    #[test]
    fn decrypts_v10_and_spots_app_bound() {
        let key = [7u8; 32];
        let sealed = encrypt_v10(&key, b"hunter2").unwrap();
        assert!(matches!(decrypt(Some(&key), &sealed), Secret::Plain(p) if p == b"hunter2"));
        assert!(matches!(decrypt(Some(&[8u8; 32]), &sealed), Secret::Failed));
        assert!(matches!(
            decrypt(Some(&key), b"v20abcdef"),
            Secret::AppBound
        ));
    }

    #[test]
    fn reads_bookmarks_bar_first_without_trash() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"roots":{
              "other":{"type":"folder","children":[{"type":"url","name":"Other","url":"https://other.example/"}]},
              "bookmark_bar":{"type":"folder","children":[
                {"type":"folder","name":"News","children":[{"type":"url","name":"BBC","url":"https://bbc.com/"}]},
                {"type":"url","name":"Dup","url":"https://other.example/"},
                {"type":"url","name":"JS","url":"javascript:void(0)"}]},
              "custom_root":{"trash":{"type":"folder","name":"Trash","children":[{"type":"url","name":"Gone","url":"https://gone.example/"}]},
                             "speedDial":{"type":"folder","name":"Speed Dials","children":[{"type":"url","name":"Dial","url":"https://dial.example/"}]}},
              "sync_transaction_version":"1"}}"#,
        )
        .unwrap();
        let marks = read_bookmarks(&json);
        let urls: Vec<_> = marks.iter().map(|b| b.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://bbc.com/",
                "https://other.example/",
                "https://dial.example/"
            ]
        );
        assert_eq!(marks[1].title, "Dup");
    }

    fn history_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE urls(id INTEGER PRIMARY KEY, url TEXT, title TEXT);
             CREATE TABLE visits(id INTEGER PRIMARY KEY, url INTEGER, visit_time INTEGER);
             INSERT INTO urls VALUES (1, 'https://a.example/', 'A'), (2, 'chrome://settings', 'S');
             INSERT INTO visits VALUES (1, 1, 13343946800000000), (2, 2, 13343946900000000),
                                       (3, 1, 13343947000000000);",
        )
        .unwrap();
        db
    }

    #[test]
    fn reads_history_newest_first() {
        let visits = read_history(&history_db()).unwrap();
        assert_eq!(visits.len(), 2);
        assert_eq!(visits[0].time, 1_699_473_400);
        assert_eq!(visits[0].title, "A");
    }

    #[test]
    fn reads_logins_and_cookies() {
        let key = [9u8; 32];
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE logins(origin_url TEXT, action_url TEXT, username_element TEXT,
               username_value TEXT, password_element TEXT, password_value BLOB,
               date_created INTEGER, blacklisted_by_user INTEGER);
             CREATE TABLE meta(key TEXT, value TEXT);
             INSERT INTO meta VALUES ('version', '24');
             CREATE TABLE cookies(host_key TEXT, name TEXT, value TEXT, encrypted_value BLOB,
               path TEXT, expires_utc INTEGER, is_secure INTEGER, is_httponly INTEGER,
               samesite INTEGER, has_expires INTEGER);",
        )
        .unwrap();
        let add_login = |url: &str, user: &str, secret: Vec<u8>, never: i64| {
            db.execute(
                "INSERT INTO logins VALUES (?1, '', 'email', ?2, 'pass', ?3, 0, ?4)",
                rusqlite::params![url, user, secret, never],
            )
            .unwrap();
        };
        add_login(
            "https://site.example/login",
            "anna",
            encrypt_v10(&key, b"pw1").unwrap(),
            0,
        );
        add_login(
            "https://locked.example/",
            "anna",
            b"v20xxxxxxxxxxxxxxxxxxxxxxxxxxxx".to_vec(),
            0,
        );
        add_login("https://never.example/", "", Vec::new(), 1);
        let (logins, locked) = read_logins(&db, Some(&key)).unwrap();
        assert_eq!(locked, 1);
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].origin, "https://site.example");
        assert_eq!(logins[0].password, "pw1");

        let host_hash = [0u8; 32];
        let value = encrypt_v10(&key, &[&host_hash[..], b"session"].concat()).unwrap();
        let far = from_unix(4_000_000_000);
        db.execute(
            "INSERT INTO cookies VALUES ('.site.example', 'sid', '', ?1, '/', ?2, 1, 1, 0, 1)",
            rusqlite::params![value, far],
        )
        .unwrap();
        db.execute(
            "INSERT INTO cookies VALUES ('old.example', 'x', 'y', x'', '/', ?1, 0, 0, -1, 1)",
            rusqlite::params![from_unix(1_000)],
        )
        .unwrap();
        let (cookies, locked) = read_cookies(&db, Some(&key)).unwrap();
        assert_eq!(locked, 0);
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].value, "session");
        assert_eq!(cookies[0].same_site, SameSite::None);
        assert_eq!(cookies[0].expires, Some(4_000_000_000.0));
    }
}
