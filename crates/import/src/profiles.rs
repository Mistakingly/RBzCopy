//! Finds the browsers installed for this user and their profiles.

use std::path::{Path, PathBuf};

use crate::{Family, Profile};

/// Where a browser keeps its data.
#[allow(dead_code)] // each platform uses some of these
enum Base {
    /// %LOCALAPPDATA% on Windows.
    Local,
    /// %APPDATA% on Windows.
    Roaming,
    /// The home folder (Linux).
    Home,
    /// ~/Library/Application Support (macOS).
    AppSupport,
}

struct Known {
    browser: &'static str,
    family: Family,
    base: Base,
    path: &'static str,
}

const fn known(browser: &'static str, family: Family, base: Base, path: &'static str) -> Known {
    Known {
        browser,
        family,
        base,
        path,
    }
}

#[cfg(windows)]
const KNOWN: &[Known] = &[
    known(
        "Chrome",
        Family::Chromium,
        Base::Local,
        "Google/Chrome/User Data",
    ),
    known(
        "Edge",
        Family::Chromium,
        Base::Local,
        "Microsoft/Edge/User Data",
    ),
    known(
        "Opera",
        Family::Chromium,
        Base::Roaming,
        "Opera Software/Opera Stable",
    ),
    known(
        "Opera GX",
        Family::Chromium,
        Base::Roaming,
        "Opera Software/Opera GX Stable",
    ),
    known(
        "Brave",
        Family::Chromium,
        Base::Local,
        "BraveSoftware/Brave-Browser/User Data",
    ),
    known(
        "Vivaldi",
        Family::Chromium,
        Base::Local,
        "Vivaldi/User Data",
    ),
    known("Zen", Family::Firefox, Base::Roaming, "zen"),
    known("Firefox", Family::Firefox, Base::Roaming, "Mozilla/Firefox"),
    known("LibreWolf", Family::Firefox, Base::Roaming, "librewolf"),
    known("Floorp", Family::Firefox, Base::Roaming, "Floorp"),
    known("Waterfox", Family::Firefox, Base::Roaming, "Waterfox"),
];

#[cfg(target_os = "macos")]
const KNOWN: &[Known] = &[
    known(
        "Chrome",
        Family::Chromium,
        Base::AppSupport,
        "Google/Chrome",
    ),
    known("Edge", Family::Chromium, Base::AppSupport, "Microsoft Edge"),
    known(
        "Opera",
        Family::Chromium,
        Base::AppSupport,
        "com.operasoftware.Opera",
    ),
    known(
        "Brave",
        Family::Chromium,
        Base::AppSupport,
        "BraveSoftware/Brave-Browser",
    ),
    known("Vivaldi", Family::Chromium, Base::AppSupport, "Vivaldi"),
    known("Zen", Family::Firefox, Base::AppSupport, "zen"),
    known("Firefox", Family::Firefox, Base::AppSupport, "Firefox"),
];

#[cfg(not(any(windows, target_os = "macos")))]
const KNOWN: &[Known] = &[
    known(
        "Chrome",
        Family::Chromium,
        Base::Home,
        ".config/google-chrome",
    ),
    known("Chromium", Family::Chromium, Base::Home, ".config/chromium"),
    known(
        "Edge",
        Family::Chromium,
        Base::Home,
        ".config/microsoft-edge",
    ),
    known("Opera", Family::Chromium, Base::Home, ".config/opera"),
    known(
        "Brave",
        Family::Chromium,
        Base::Home,
        ".config/BraveSoftware/Brave-Browser",
    ),
    known("Vivaldi", Family::Chromium, Base::Home, ".config/vivaldi"),
    known("Zen", Family::Firefox, Base::Home, ".zen"),
    known("Firefox", Family::Firefox, Base::Home, ".mozilla/firefox"),
    known("LibreWolf", Family::Firefox, Base::Home, ".librewolf"),
    known("Floorp", Family::Firefox, Base::Home, ".floorp"),
];

fn base_dir(base: &Base) -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).map(PathBuf::from);
    match base {
        Base::Local => var("LOCALAPPDATA"),
        Base::Roaming => var("APPDATA"),
        Base::Home => var("HOME"),
        Base::AppSupport => var("HOME").map(|h| h.join("Library/Application Support")),
    }
}

/// Every profile of every supported browser found for this user.
pub fn find_profiles() -> Vec<Profile> {
    let mut out = Vec::new();
    for known in KNOWN {
        let Some(base) = base_dir(&known.base) else {
            continue;
        };
        let root = base.join(known.path);
        if !root.is_dir() {
            continue;
        }
        let found = match known.family {
            Family::Chromium => chromium_profiles(known.browser, &root),
            Family::Firefox => firefox_profiles(known.browser, &root),
        };
        out.extend(found);
    }
    out
}

/// The profiles in a Chromium "User Data" folder. Opera keeps its only
/// profile in that folder itself.
pub fn chromium_profiles(browser: &str, root: &Path) -> Vec<Profile> {
    let local_state: Option<serde_json::Value> = std::fs::read_to_string(root.join("Local State"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok());
    let display_name = |dir: &str| {
        local_state
            .as_ref()
            .and_then(|s| s.pointer(&format!("/profile/info_cache/{}/name", escape(dir))))
            .and_then(|n| n.as_str())
            .map(str::to_string)
    };
    let is_profile = |dir: &Path| {
        ["History", "Bookmarks", "Login Data"]
            .iter()
            .any(|f| dir.join(f).is_file())
    };

    let mut found = Vec::new();
    if is_profile(root) {
        found.push((root.to_path_buf(), "Default".to_string()));
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name == "System Profile" || name == "Guest Profile" || !is_profile(&dir) {
            continue;
        }
        let label = display_name(&name).unwrap_or_else(|| name.clone());
        found.push((dir, label));
    }
    let many = found.len() > 1;
    found
        .into_iter()
        .map(|(dir, name)| Profile {
            browser: browser.to_string(),
            name,
            family: Family::Chromium,
            dir,
            root: root.to_path_buf(),
            one_of_many: many,
        })
        .collect()
}

/// Escapes a key for a JSON pointer.
fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

/// The profiles listed in a Firefox-style profiles.ini, or failing that,
/// the folders in its Profiles folder.
pub fn firefox_profiles(browser: &str, root: &Path) -> Vec<Profile> {
    let mut found: Vec<(PathBuf, String)> = Vec::new();
    if let Ok(ini) = std::fs::read_to_string(root.join("profiles.ini")) {
        let mut section = String::new();
        let (mut name, mut path, mut relative) = (None::<String>, None::<String>, true);
        let mut flush = |section: &str,
                         name: &mut Option<String>,
                         path: &mut Option<String>,
                         relative: bool| {
            if section.starts_with("Profile")
                && let Some(p) = path.take()
            {
                let dir = if relative {
                    root.join(&p)
                } else {
                    PathBuf::from(&p)
                };
                let label = name.take().unwrap_or_else(|| p.clone());
                found.push((dir, label));
            }
            *name = None;
            *path = None;
        };
        for line in ini.lines().map(str::trim) {
            if let Some(next) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                flush(&section, &mut name, &mut path, relative);
                section = next.to_string();
                relative = true;
            } else if let Some((key, value)) = line.split_once('=') {
                match key.trim() {
                    "Name" => name = Some(value.trim().to_string()),
                    "Path" => path = Some(value.trim().to_string()),
                    "IsRelative" => relative = value.trim() != "0",
                    _ => {}
                }
            }
        }
        flush(&section, &mut name, &mut path, relative);
    }
    if found.is_empty() {
        for entry in std::fs::read_dir(root.join("Profiles"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let dir = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            let label = name
                .split_once('.')
                .map_or(name.as_str(), |(_, n)| n)
                .to_string();
            found.push((dir, label));
        }
    }
    found.retain(|(dir, _)| dir.join("places.sqlite").is_file());
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.dedup_by(|a, b| a.0 == b.0);
    let many = found.len() > 1;
    found
        .into_iter()
        .map(|(dir, name)| Profile {
            browser: browser.to_string(),
            name,
            family: Family::Firefox,
            root: dir.clone(),
            dir,
            one_of_many: many,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_firefox_profiles_from_ini() {
        let tmp = crate::sqlite::TempDir::new().unwrap();
        let root = tmp.path();
        for dir in [
            "Profiles/abc.default-release",
            "Profiles/def.work",
            "Profiles/empty",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("Profiles/abc.default-release/places.sqlite"), "").unwrap();
        std::fs::write(root.join("Profiles/def.work/places.sqlite"), "").unwrap();
        std::fs::write(
            root.join("profiles.ini"),
            "[Install1]\nDefault=Profiles/abc.default-release\n\n[Profile1]\nName=work\nIsRelative=1\nPath=Profiles/def.work\n\n[Profile0]\nName=default-release\nIsRelative=1\nPath=Profiles/abc.default-release\nDefault=1\n\n[Profile2]\nName=empty\nIsRelative=1\nPath=Profiles/empty\n",
        )
        .unwrap();
        let found = firefox_profiles("Zen", root);
        let names: Vec<_> = found.iter().map(|p| p.label()).collect();
        assert_eq!(names, ["Zen (default-release)", "Zen (work)"]);
    }

    #[test]
    fn finds_chromium_profiles() {
        let tmp = crate::sqlite::TempDir::new().unwrap();
        let root = tmp.path();
        for dir in ["Default", "Profile 1", "System Profile", "Crashpad"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("Default/History"), "").unwrap();
        std::fs::write(root.join("Profile 1/Bookmarks"), "{}").unwrap();
        std::fs::write(root.join("System Profile/History"), "").unwrap();
        std::fs::write(
            root.join("Local State"),
            r#"{"profile":{"info_cache":{"Default":{"name":"Anna"},"Profile 1":{"name":"Work"}}}}"#,
        )
        .unwrap();
        let found = chromium_profiles("Chrome", root);
        let names: Vec<_> = found.iter().map(|p| p.label()).collect();
        assert_eq!(names, ["Chrome (Anna)", "Chrome (Work)"]);

        // Opera: the profile is the folder itself.
        let opera = crate::sqlite::TempDir::new().unwrap();
        std::fs::write(opera.path().join("History"), "").unwrap();
        let found = chromium_profiles("Opera", opera.path());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label(), "Opera");
    }
}
