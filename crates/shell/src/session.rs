//! The open tabs, saved after every change so they come back on the next
//! launch. One line per tab: `flags<TAB>url<TAB>title`, where flags holds
//! `p` for a pinned tab and `a` for the tab that was active.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    pub pinned: bool,
    pub active: bool,
}

/// Set when another RBz owns the saved tabs (see instance.rs).
static OFF: AtomicBool = AtomicBool::new(false);

/// Leaves the saved tabs alone from now on: nothing is loaded or saved.
pub fn turn_off() {
    OFF.store(true, Ordering::Relaxed);
}

fn file() -> Option<PathBuf> {
    if OFF.load(Ordering::Relaxed) {
        return None;
    }
    Some(crate::config_dir()?.join("session.tsv"))
}

pub fn load() -> Vec<SavedTab> {
    file()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

pub fn save(tabs: &[SavedTab]) {
    let Some(path) = file() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(err) = std::fs::write(&path, serialize(tabs)) {
        eprintln!(
            "rbz: could not save the session to {}: {err}",
            path.display()
        );
    }
}

fn clean(field: &str) -> String {
    field.replace(['\t', '\n', '\r'], " ")
}

fn serialize(tabs: &[SavedTab]) -> String {
    tabs.iter()
        .map(|t| {
            let flags = format!(
                "{}{}",
                if t.pinned { "p" } else { "" },
                if t.active { "a" } else { "" }
            );
            format!("{flags}\t{}\t{}\n", clean(&t.url), clean(&t.title))
        })
        .collect()
}

fn parse(text: &str) -> Vec<SavedTab> {
    text.lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let flags = parts.next()?;
            let url = parts.next()?.trim();
            let title = parts.next().unwrap_or("");
            (!url.is_empty()).then(|| SavedTab {
                url: url.to_string(),
                title: title.to_string(),
                pinned: flags.contains('p'),
                active: flags.contains('a'),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let tabs = vec![
            SavedTab {
                url: "https://www.youtube.com/".into(),
                title: "YouTube".into(),
                pinned: true,
                active: false,
            },
            SavedTab {
                url: "https://example.com/".into(),
                title: String::new(),
                pinned: false,
                active: true,
            },
        ];
        assert_eq!(parse(&serialize(&tabs)), tabs);
    }

    #[test]
    fn tabs_in_titles_do_not_break_lines() {
        let tabs = vec![SavedTab {
            url: "https://a.example/".into(),
            title: "one\ttwo\nthree".into(),
            ..SavedTab::default()
        }];
        assert_eq!(parse(&serialize(&tabs))[0].title, "one two three");
    }

    #[test]
    fn skips_malformed_lines() {
        assert_eq!(
            parse("\n  \np\thttps://x.example/\tX\nno-tabs-here\n").len(),
            1
        );
    }
}
