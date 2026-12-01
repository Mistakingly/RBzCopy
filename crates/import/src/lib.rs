//! Imports browsing data from other browsers installed on this computer:
//! history, bookmarks, saved passwords and cookies (which keep you signed
//! in to sites).
//!
//! Supported: Chromium-based browsers (Chrome, Edge, Opera, Opera GX, Brave,
//! Vivaldi) and Firefox-based ones (Firefox, Zen, LibreWolf, Floorp,
//! Waterfox). Reading never changes the other browser's files: each
//! database is copied to a temporary folder first, which also lets most of
//! them be read while that browser is open.
//!
//! The crate has no user interface and no knowledge of RBz's own storage,
//! apart from [`webview2`], which saves passwords into a WebView2 profile.

mod chromium;
mod csv;
mod der;
#[cfg(windows)]
mod dpapi;
mod firefox;
mod nss;
mod profiles;
mod sqlite;
#[cfg(windows)]
pub mod webview2;

pub use csv::read_password_csv;
pub use profiles::find_profiles;

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    /// Chrome, Edge, Opera, Brave, Vivaldi.
    Chromium,
    /// Firefox, Zen, LibreWolf, Floorp, Waterfox.
    Firefox,
}

/// One profile of another browser.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Profile {
    /// The browser's name, such as "Chrome" or "Zen".
    pub browser: String,
    /// The profile's name inside that browser, such as "Default".
    pub name: String,
    pub family: Family,
    /// The profile folder (with History or places.sqlite in it).
    pub dir: PathBuf,
    /// For Chromium browsers, the folder holding "Local State" (and the
    /// password and cookie key). The profile folder for Firefox browsers.
    pub root: PathBuf,
    /// Whether the browser has more than one profile, so the name matters.
    pub one_of_many: bool,
}

impl Profile {
    /// "Chrome" or, when it has several profiles, "Chrome (Work)".
    pub fn label(&self) -> String {
        if self.one_of_many {
            format!("{} ({})", self.browser, self.name)
        } else {
            self.browser.clone()
        }
    }
}

/// What to import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub history: bool,
    pub bookmarks: bool,
    pub passwords: bool,
    pub cookies: bool,
}

impl Choice {
    pub const ALL: Self = Self {
        history: true,
        bookmarks: true,
        passwords: true,
        cookies: true,
    };
}

/// A visit to a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visit {
    /// Seconds since the Unix epoch.
    pub time: u64,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
}

/// A saved sign-in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    /// The site, as `scheme://host[:port]`.
    pub origin: String,
    /// The sign-in page, when known (otherwise the same as `origin`).
    pub url: String,
    /// Where the form is sent, when known.
    pub action: String,
    pub username_field: String,
    pub password_field: String,
    pub username: String,
    pub password: String,
    /// When it was saved, in seconds since the Unix epoch (0 if unknown).
    pub created: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    /// Not set; the browser decides (Lax nowadays).
    Unspecified,
    None,
    Lax,
    Strict,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// The host; with a leading dot it also covers subdomains.
    pub domain: String,
    pub path: String,
    /// Seconds since the Unix epoch; `None` for a session cookie.
    pub expires: Option<f64>,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: SameSite,
}

/// Everything read from one profile, and what could not be read.
#[derive(Debug, Default, Clone)]
pub struct Imported {
    /// Newest first.
    pub history: Vec<Visit>,
    pub bookmarks: Vec<Bookmark>,
    pub logins: Vec<Login>,
    pub cookies: Vec<Cookie>,
    /// Things that could not be imported, in words for the person.
    pub problems: Vec<String>,
    /// A Firefox-based profile whose passwords need its primary password
    /// (none was given, or it was wrong).
    pub needs_primary_password: bool,
}

/// History visits read from one profile, at most.
pub const MAX_VISITS: usize = 5000;

/// Reads what `choice` asks for from `profile`. `primary_password` unlocks
/// the saved passwords of a Firefox-based profile that has one; pass "" if
/// none was given.
pub fn import(profile: &Profile, choice: Choice, primary_password: &str) -> Imported {
    let mut out = Imported::default();
    let tmp = match sqlite::TempDir::new() {
        Ok(tmp) => tmp,
        Err(err) => {
            out.problems
                .push(format!("Could not make a temporary folder: {err}"));
            return out;
        }
    };
    match profile.family {
        Family::Chromium => chromium::import(profile, choice, &tmp, &mut out),
        Family::Firefox => firefox::import(profile, choice, primary_password, &tmp, &mut out),
    }
    out
}

/// `scheme://host[:port]` of a URL, lower-cased, or None if it has no host.
pub(crate) fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit('@').next()?;
    if host.is_empty() || scheme.is_empty() {
        return None;
    }
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase()
    ))
}

pub(crate) fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        assert_eq!(
            origin_of("https://Accounts.Google.com/signin?x=1").as_deref(),
            Some("https://accounts.google.com")
        );
        assert_eq!(
            origin_of("http://localhost:8080").as_deref(),
            Some("http://localhost:8080")
        );
        assert_eq!(origin_of("nonsense"), None);
    }
}
