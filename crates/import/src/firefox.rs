//! Firefox and Firefox-based browsers (Zen, LibreWolf, Floorp, Waterfox),
//! which share one profile format: places.sqlite for history and bookmarks,
//! logins.json + key4.db for passwords, cookies.sqlite for cookies.

use rusqlite::Connection;

use crate::nss::{KeyError, Keys};
use crate::sqlite::{OpenError, TempDir, has_column, open_copy};
use crate::{Bookmark, Choice, Cookie, Imported, Login, Profile, SameSite, Visit, is_web};

pub(crate) fn import(
    profile: &Profile,
    choice: Choice,
    primary_password: &str,
    tmp: &TempDir,
    out: &mut Imported,
) {
    let name = &profile.browser;
    if choice.history || choice.bookmarks {
        match open_copy(&profile.dir.join("places.sqlite"), tmp) {
            Ok(db) => {
                if choice.history {
                    match read_history(&db) {
                        Ok(visits) => out.history = visits,
                        Err(err) => out.problems.push(format!("{name} history: {err}")),
                    }
                }
                if choice.bookmarks {
                    match read_bookmarks(&db) {
                        Ok(marks) => out.bookmarks = marks,
                        Err(err) => out.problems.push(format!("{name} bookmarks: {err}")),
                    }
                }
            }
            Err(err) => out.problems.push(open_problem(name, "history", err)),
        }
    }
    if choice.passwords {
        read_logins(profile, primary_password, tmp, out);
    }
    if choice.cookies {
        match open_copy(&profile.dir.join("cookies.sqlite"), tmp) {
            Ok(db) => match read_cookies(&db) {
                Ok(cookies) => out.cookies = cookies,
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
        OpenError::InUse => {
            format!("{browser} is using its {what}. Close {browser} and import again.")
        }
        OpenError::Missing => format!("{browser} has no {what}."),
        OpenError::Other(err) => format!("{browser} {what}: {err}"),
    }
}

pub(crate) fn read_history(db: &Connection) -> rusqlite::Result<Vec<Visit>> {
    let mut statement = db.prepare(
        "SELECT p.url, p.title, v.visit_date FROM moz_historyvisits v \
         JOIN moz_places p ON p.id = v.place_id ORDER BY v.visit_date DESC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Visit {
            url: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            time: u64::try_from(row.get::<_, i64>(2)? / 1_000_000).unwrap_or(0),
        })
    })?;
    Ok(rows
        .flatten()
        .filter(|v| is_web(&v.url))
        .take(crate::MAX_VISITS)
        .collect())
}

/// Bookmarks, the bookmarks toolbar first.
pub(crate) fn read_bookmarks(db: &Connection) -> rusqlite::Result<Vec<Bookmark>> {
    let mut statement = db.prepare(
        "SELECT p.url, b.title FROM moz_bookmarks b JOIN moz_places p ON p.id = b.fk \
         WHERE b.type = 1 \
         ORDER BY (SELECT f.guid FROM moz_bookmarks f WHERE f.id = b.parent) != 'toolbar_____', \
                  b.parent, b.position",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Bookmark {
            url: row.get(0)?,
            title: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        })
    })?;
    let mut out: Vec<Bookmark> = Vec::new();
    for mark in rows.flatten() {
        if is_web(&mark.url) && !out.iter().any(|b| b.url == mark.url) {
            out.push(mark);
        }
    }
    Ok(out)
}

pub(crate) fn read_cookies(db: &Connection) -> rusqlite::Result<Vec<Cookie>> {
    // Containers and per-site partitioned cookies are left out: they would
    // leak between sites once merged into one cookie jar.
    let filter = if has_column(db, "moz_cookies", "originAttributes") {
        "WHERE originAttributes = ''"
    } else {
        ""
    };
    let mut statement = db.prepare(&format!(
        "SELECT host, name, value, path, expiry, isSecure, isHttpOnly, sameSite \
         FROM moz_cookies {filter}"
    ))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64());
    let rows = statement.query_map([], |row| {
        let expiry: i64 = row.get(4)?;
        // Newer Firefox versions store milliseconds.
        let expires = if expiry > 100_000_000_000 {
            expiry as f64 / 1000.0
        } else {
            expiry as f64
        };
        Ok(Cookie {
            domain: row.get(0)?,
            name: row.get(1)?,
            value: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
            path: row.get(3)?,
            expires: Some(expires),
            secure: row.get(5)?,
            http_only: row.get(6)?,
            same_site: match row.get::<_, i64>(7)? {
                0 => SameSite::None,
                1 => SameSite::Lax,
                2 => SameSite::Strict,
                _ => SameSite::Unspecified,
            },
        })
    })?;
    Ok(rows
        .flatten()
        .filter(|c| c.expires.is_none_or(|e| e > now))
        .collect())
}

fn read_logins(profile: &Profile, primary_password: &str, tmp: &TempDir, out: &mut Imported) {
    let name = &profile.browser;
    let Ok(text) = std::fs::read_to_string(profile.dir.join("logins.json")) else {
        return; // no saved passwords
    };
    let json: serde_json::Value = match serde_json::from_str(&text) {
        Ok(json) => json,
        Err(err) => {
            out.problems.push(format!("{name} passwords: {err}"));
            return;
        }
    };
    // Read the key through a copy, like the databases.
    let key_db = profile.dir.join("key4.db");
    let copy = tmp.path().join("key4.db");
    if std::fs::copy(&key_db, &copy).is_err() {
        out.problems
            .push(format!("{name} passwords: its key4.db file can't be read."));
        return;
    }
    let keys = match Keys::open(&copy, primary_password) {
        Ok(keys) => keys,
        Err(KeyError::PrimaryPassword) => {
            out.needs_primary_password = true;
            out.problems.push(if primary_password.is_empty() {
                format!("{name} protects its passwords with a primary password. Enter it to import them.")
            } else {
                format!("That isn't {name}'s primary password.")
            });
            return;
        }
        Err(KeyError::Unreadable(err)) => {
            out.problems.push(format!("{name} passwords: {err}"));
            return;
        }
    };
    out.logins = logins_from_json(&json, &keys);
}

pub(crate) fn logins_from_json(json: &serde_json::Value, keys: &Keys) -> Vec<Login> {
    let mut out = Vec::new();
    for entry in json
        .get("logins")
        .and_then(|l| l.as_array())
        .into_iter()
        .flatten()
    {
        let field = |key: &str| {
            entry
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        let host = field("hostname");
        let Some(origin) = crate::origin_of(&host).filter(|_| is_web(&host)) else {
            continue;
        };
        let (Some(username), Some(password)) = (
            keys.decrypt(&field("encryptedUsername")),
            keys.decrypt(&field("encryptedPassword")),
        ) else {
            continue;
        };
        if password.is_empty() {
            continue;
        }
        let created = entry
            .get("timeCreated")
            .and_then(|t| t.as_u64())
            .unwrap_or(0)
            / 1000;
        out.push(Login {
            url: format!("{origin}/"),
            action: field("formSubmitURL"),
            username_field: field("usernameField"),
            password_field: field("passwordField"),
            origin,
            username,
            password,
            created,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn reads_logins_json_with_real_nss_keys() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/firefox");
        let keys = Keys::open(&dir.join("key4.db"), "").unwrap();
        let json = serde_json::from_str(&std::fs::read_to_string(dir.join("logins.json")).unwrap())
            .unwrap();
        let logins = logins_from_json(&json, &keys);
        assert_eq!(logins.len(), 2);
        assert_eq!(logins[0].origin, "https://accounts.example.com");
        assert_eq!(logins[0].username, "anna@example.com");
        assert_eq!(logins[0].password, "hunter2 é✓");
        assert_eq!(logins[0].username_field, "email");
        assert_eq!(logins[0].created, 1_700_000_000);
        assert_eq!(logins[1].username, "");
    }

    #[test]
    fn imports_a_whole_profile() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("profile");
        std::fs::create_dir_all(&dir).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/firefox");
        for file in ["key4.db", "logins.json"] {
            std::fs::copy(fixtures.join(file), dir.join(file)).unwrap();
        }
        let places = Connection::open(dir.join("places.sqlite")).unwrap();
        places
            .execute_batch(
                "CREATE TABLE moz_places(id INTEGER PRIMARY KEY, url TEXT, title TEXT);
                 CREATE TABLE moz_historyvisits(id INTEGER PRIMARY KEY, place_id INTEGER, visit_date INTEGER);
                 CREATE TABLE moz_bookmarks(id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER,
                   parent INTEGER, position INTEGER, title TEXT, guid TEXT);
                 INSERT INTO moz_places VALUES (1, 'https://zen-browser.app/', 'Zen'),
                   (2, 'https://news.example/', NULL), (3, 'place:sort=8', NULL);
                 INSERT INTO moz_historyvisits VALUES (1, 1, 1700000000000000), (2, 2, 1700000100000000),
                   (3, 3, 1700000200000000);
                 INSERT INTO moz_bookmarks VALUES (1, 2, NULL, 0, 0, '', 'root________'),
                   (2, 2, NULL, 1, 0, 'menu', 'menu________'), (3, 2, NULL, 1, 1, 'toolbar', 'toolbar_____'),
                   (4, 1, 2, 2, 0, 'News', 'a'), (5, 1, 1, 3, 0, 'Zen', 'b'), (6, 1, 3, 3, 1, 'Recent', 'c');",
            )
            .unwrap();
        drop(places);
        let cookies = Connection::open(dir.join("cookies.sqlite")).unwrap();
        cookies
            .execute_batch(
                "CREATE TABLE moz_cookies(id INTEGER PRIMARY KEY, originAttributes TEXT, name TEXT,
                   value TEXT, host TEXT, path TEXT, expiry INTEGER, isSecure INTEGER,
                   isHttpOnly INTEGER, sameSite INTEGER);
                 INSERT INTO moz_cookies VALUES (1, '', 'sid', 'abc', '.github.com', '/', 4000000000000, 1, 1, 1),
                   (2, '^userContextId=2', 'sid', 'work', '.github.com', '/', 4000000000, 1, 1, 1),
                   (3, '', 'old', 'x', 'example.com', '/', 1000, 0, 0, 0);",
            )
            .unwrap();
        drop(cookies);

        let profile = Profile {
            browser: "Zen".into(),
            name: "Default".into(),
            family: crate::Family::Firefox,
            dir: dir.clone(),
            root: dir,
            one_of_many: false,
        };
        let got = crate::import(&profile, Choice::ALL, "");
        assert!(got.problems.is_empty(), "{:?}", got.problems);
        let urls: Vec<_> = got.history.iter().map(|v| v.url.as_str()).collect();
        assert_eq!(urls, ["https://news.example/", "https://zen-browser.app/"]);
        assert_eq!(got.history[1].time, 1_700_000_000);
        let marks: Vec<_> = got.bookmarks.iter().map(|b| b.title.as_str()).collect();
        assert_eq!(marks, ["Zen", "News"]);
        assert_eq!(got.logins.len(), 2);
        assert_eq!(got.cookies.len(), 1);
        assert_eq!(got.cookies[0].value, "abc");
        assert_eq!(got.cookies[0].expires, Some(4_000_000_000.0));

        let locked = crate::import(&profile, Choice::ALL, "wrong");
        assert!(locked.needs_primary_password);
        assert!(locked.logins.is_empty());
        assert_eq!(locked.history.len(), 2);
    }
}
