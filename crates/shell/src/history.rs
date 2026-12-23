//! Browsing history, kept in memory and in an append-only log file.
//!
//! Each line of `history.tsv` is either a visit, `V<TAB>time<TAB>url`, or a
//! title for the visit at that time, `T<TAB>time<TAB>title`. Appending keeps
//! each page load to one small write; the file is compacted on start-up.

use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Visits kept; older ones are dropped when the file is compacted.
const MAX_ENTRIES: usize = 5000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Seconds since the Unix epoch.
    pub time: u64,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Default)]
pub struct History {
    /// Oldest first.
    entries: Vec<Entry>,
    path: Option<PathBuf>,
}

impl History {
    pub fn load() -> Self {
        let path = crate::config_dir().map(|dir| dir.join("history.tsv"));
        let entries = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| parse(&text))
            .unwrap_or_default();
        let history = Self { entries, path };
        history.compact();
        history
    }

    /// Newest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().rev()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a finished page load. Reloads of the page just visited are
    /// not recorded again.
    pub fn record_visit(&mut self, url: &str, title: &str) {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return;
        }
        if self.entries.last().is_some_and(|e| e.url == url) {
            return;
        }
        let mut time = now();
        // Keep times unique: a title update finds its visit by time.
        if let Some(last) = self.entries.last() {
            time = time.max(last.time + 1);
        }
        self.entries.push(Entry {
            time,
            url: url.to_string(),
            title: String::new(),
        });
        self.append(&format!("V\t{time}\t{}\n", clean(url)));
        self.record_title(url, title);
    }

    /// Sets the title of the most recent visit to `url`.
    pub fn record_title(&mut self, url: &str, title: &str) {
        let Some(entry) = self
            .entries
            .iter_mut()
            .rev()
            .take(50)
            .find(|e| e.url == url)
        else {
            return;
        };
        if entry.title == title || title.is_empty() {
            return;
        }
        entry.title = title.to_string();
        let line = format!("T\t{}\t{}\n", entry.time, clean(title));
        self.append(&line);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }

    fn append(&self, line: &str) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        if let Ok(mut file) = file {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// Rewrites the file with one line per visit, keeping the newest ones.
    fn compact(&self) {
        let Some(path) = &self.path else { return };
        if self.entries.is_empty() {
            return;
        }
        let _ = std::fs::write(path, serialize(&self.entries));
    }
}

impl History {
    /// Adds visits imported from another browser, keeping the newest
    /// visits overall. Returns how many were added.
    #[cfg_attr(not(feature = "importer"), allow(dead_code))]
    pub fn import(&mut self, visits: Vec<Entry>) -> usize {
        let before = self.entries.len();
        let known: std::collections::HashSet<(u64, String)> = self
            .entries
            .iter()
            .map(|e| (e.time, e.url.clone()))
            .collect();
        self.entries.extend(
            visits
                .into_iter()
                .filter(|v| !known.contains(&(v.time, v.url.clone()))),
        );
        let added = self.entries.len() - before;
        self.entries.sort_by_key(|e| e.time);
        // Times must stay unique: a title update finds its visit by time.
        for i in 1..self.entries.len() {
            if self.entries[i].time <= self.entries[i - 1].time {
                self.entries[i].time = self.entries[i - 1].time + 1;
            }
        }
        let excess = self.entries.len().saturating_sub(MAX_ENTRIES);
        self.entries.drain(..excess);
        self.compact();
        added.min(self.entries.len())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn clean(field: &str) -> String {
    field.replace(['\t', '\n', '\r'], " ")
}

fn serialize(entries: &[Entry]) -> String {
    let mut out = String::new();
    for e in entries {
        out.push_str(&format!("V\t{}\t{}\n", e.time, clean(&e.url)));
        if !e.title.is_empty() {
            out.push_str(&format!("T\t{}\t{}\n", e.time, clean(&e.title)));
        }
    }
    out
}

fn parse(text: &str) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(kind), Some(time), Some(value)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(time) = time.parse::<u64>() else {
            continue;
        };
        match kind {
            "V" => entries.push(Entry {
                time,
                url: value.to_string(),
                title: String::new(),
            }),
            "T" => {
                if let Some(entry) = entries.iter_mut().rev().find(|e| e.time == time) {
                    entry.title = value.to_string();
                }
            }
            _ => {}
        }
    }
    let excess = entries.len().saturating_sub(MAX_ENTRIES);
    entries.drain(..excess);
    entries
}

/// One row of the address bar dropdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Suggestion {
    /// A past web search, by what was typed.
    Search(String),
    /// A page from history.
    Page { url: String, title: String },
}

/// The search terms of a Google search URL, if it is one.
pub fn search_terms(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let (host, path) = rest.split_once('/')?;
    if !host.ends_with("google.com") || !path.starts_with("search?") {
        return None;
    }
    let query = path.split_once('?')?.1.split('#').next()?;
    let value = query.split('&').find_map(|pair| pair.strip_prefix("q="))?;
    let terms = decode_query(value);
    (!terms.trim().is_empty()).then_some(terms)
}

/// The byte that two hex digits stand for.
fn hex_byte(digits: &[u8]) -> Option<u8> {
    let digit = |b: u8| char::from(b).to_digit(16);
    u8::try_from(digit(digits[0])? * 16 + digit(digits[1])?).ok()
}

fn decode_query(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            // By bytes: the two after the % may be half of a letter.
            b'%' if let Some(byte) = bytes.get(i + 1..i + 3).and_then(hex_byte) => {
                out.push(byte);
                i += 2;
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A URL without its scheme and `www.`, as shown when autofilling.
pub fn bare(url: &str) -> &str {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
}

impl History {
    /// Inline completion for the address bar, like other browsers: when what
    /// was typed starts a site you visit, returns the completed text (the
    /// site's host, or the full address once you type past the host) and
    /// the URL to open. Prefers the most visited match.
    pub fn autofill(&self, typed: &str) -> Option<(String, String)> {
        use std::collections::HashMap;

        if typed.is_empty() || typed.contains(char::is_whitespace) || typed.contains("://") {
            return None;
        }
        let lower = typed.to_lowercase();
        let mut hosts: HashMap<String, (usize, String)> = HashMap::new();
        let mut full: HashMap<&str, usize> = HashMap::new();
        for entry in &self.entries {
            if search_terms(&entry.url).is_some() {
                continue;
            }
            let bare_url = bare(&entry.url);
            let host = bare_url.split(['/', '?', '#']).next().unwrap_or(bare_url);
            if host.to_lowercase().starts_with(&lower) {
                let scheme = if entry.url.starts_with("http://") {
                    "http"
                } else {
                    "https"
                };
                let full_host = entry.url.split(['/', '?', '#']).nth(2).unwrap_or(host);
                let slot = hosts
                    .entry(host.to_lowercase())
                    .or_insert((0, format!("{scheme}://{full_host}/")));
                slot.0 += 1;
            } else if bare_url.to_lowercase().starts_with(&lower) {
                *full.entry(entry.url.as_str()).or_insert(0) += 1;
            }
        }
        if let Some((host, (_, url))) = hosts
            .into_iter()
            .max_by_key(|(h, (n, _))| (*n, std::cmp::Reverse(h.len())))
        {
            return Some((host, url));
        }
        full.into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(url, _)| (bare(url).to_lowercase(), url.to_string()))
    }

    /// Suggestions for what has been typed so far: past searches and pages
    /// that match, ranked by how often and how recently they were used.
    /// With nothing typed, the most-used ones are suggested.
    pub fn suggest(&self, typed: &str, limit: usize) -> Vec<Suggestion> {
        use std::collections::HashMap;

        let typed = typed.trim().to_lowercase();
        let now = now();
        // Frecency: each visit is worth more the more recent it is.
        let weight = |time: u64| {
            let days = now.saturating_sub(time) / 86_400;
            match days {
                0..=3 => 100,
                4..=14 => 70,
                15..=31 => 50,
                32..=90 => 30,
                _ => 10,
            }
        };

        let mut searches: HashMap<String, (u64, String)> = HashMap::new();
        let mut pages: HashMap<&str, (u64, &str)> = HashMap::new();
        for entry in &self.entries {
            let score = weight(entry.time);
            if let Some(terms) = search_terms(&entry.url) {
                let slot = searches.entry(terms.to_lowercase()).or_insert((0, terms));
                slot.0 += score;
            } else {
                let slot = pages.entry(entry.url.as_str()).or_insert((0, ""));
                slot.0 += score;
                if !entry.title.is_empty() {
                    slot.1 = entry.title.as_str();
                }
            }
        }

        let mut ranked: Vec<(u64, Suggestion)> = Vec::new();
        for (key, (score, terms)) in searches {
            if typed.is_empty() || key.contains(&typed) {
                let bonus = if key.starts_with(&typed) { 2 } else { 1 };
                ranked.push((score * bonus, Suggestion::Search(terms)));
            }
        }
        for (url, (score, title)) in pages {
            let bare = url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_start_matches("www.");
            let lower_url = url.to_lowercase();
            if typed.is_empty()
                || lower_url.contains(&typed)
                || title.to_lowercase().contains(&typed)
            {
                let bonus = if bare.to_lowercase().starts_with(&typed) {
                    3
                } else {
                    1
                };
                ranked.push((
                    score * bonus,
                    Suggestion::Page {
                        url: url.to_string(),
                        title: title.to_string(),
                    },
                ));
            }
        }
        ranked.sort_by_key(|b| std::cmp::Reverse(b.0));
        ranked.into_iter().take(limit).map(|(_, s)| s).collect()
    }
}

/// Readable relative time for the history list.
pub fn ago(time: u64) -> String {
    let secs = now().saturating_sub(time);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory() -> History {
        History::default()
    }

    #[test]
    fn records_visits_and_titles() {
        let mut h = memory();
        h.record_visit("https://a.example/", "");
        h.record_title("https://a.example/", "A");
        h.record_visit("https://b.example/", "");
        let list: Vec<_> = h
            .entries()
            .map(|e| (e.url.as_str(), e.title.as_str()))
            .collect();
        assert_eq!(
            list,
            [("https://b.example/", ""), ("https://a.example/", "A")]
        );
    }

    #[test]
    fn skips_reloads_and_non_web_pages() {
        let mut h = memory();
        h.record_visit("https://a.example/", "A");
        h.record_visit("https://a.example/", "A");
        h.record_visit("about:blank", "");
        h.record_visit("file:///tmp/x.html", "");
        assert_eq!(h.entries().count(), 1);
    }

    #[test]
    fn log_round_trips_with_title_updates() {
        let log =
            "V\t10\thttps://a.example/\nV\t11\thttps://b.example/\nT\t10\tA\nT\t11\tB\nT\t11\tB2\n";
        let entries = parse(log);
        assert_eq!(entries[0].title, "A");
        assert_eq!(entries[1].title, "B2");
        assert_eq!(parse(&serialize(&entries)), entries);
    }

    #[test]
    fn reads_google_search_terms() {
        assert_eq!(
            search_terms("https://www.google.com/search?q=rust+browser&sca=1").as_deref(),
            Some("rust browser")
        );
        assert_eq!(
            search_terms("https://www.google.com/search?q=c%2B%2B").as_deref(),
            Some("c++")
        );
        assert_eq!(search_terms("https://www.google.com/maps"), None);
        assert_eq!(search_terms("https://example.com/search?q=x"), None);
    }

    #[test]
    fn suggests_frequent_matches_first() {
        let mut h = memory();
        h.record_visit("https://www.youtube.com/", "YouTube");
        h.record_visit("https://example.com/", "Example");
        h.record_visit("https://www.youtube.com/watch?v=1", "Video");
        h.record_visit("https://www.youtube.com/", "YouTube");
        h.record_visit("https://www.google.com/search?q=rust+lang", "");
        h.record_visit("https://www.google.com/search?q=rust+browser", "");
        h.record_visit("https://www.google.com/search?q=rust+lang", "");

        let you = h.suggest("you", 5);
        assert_eq!(
            you[0],
            Suggestion::Page {
                url: "https://www.youtube.com/".into(),
                title: "YouTube".into()
            }
        );
        assert!(
            !you.iter()
                .any(|s| matches!(s, Suggestion::Page { url, .. } if url.contains("example")))
        );

        let rust = h.suggest("rust", 5);
        assert_eq!(rust[0], Suggestion::Search("rust lang".into()));
        assert!(rust.contains(&Suggestion::Search("rust browser".into())));
    }

    #[test]
    fn autofills_frequent_sites() {
        let mut h = memory();
        h.record_visit("https://www.youtube.com/", "YouTube");
        h.record_visit("https://www.youtube.com/watch?v=1", "Video");
        h.record_visit("https://yourdomain.example/", "Other");
        h.record_visit("https://www.google.com/search?q=youtube", "");

        let (shown, url) = h.autofill("you").unwrap();
        assert_eq!(shown, "youtube.com");
        assert_eq!(url, "https://www.youtube.com/");

        let (shown, url) = h.autofill("youtube.com/wa").unwrap();
        assert_eq!(shown, "youtube.com/watch?v=1");
        assert_eq!(url, "https://www.youtube.com/watch?v=1");

        assert_eq!(h.autofill("rust lang"), None);
        assert_eq!(h.autofill("zzz"), None);
    }

    #[test]
    fn keeps_only_the_newest_entries() {
        let log: String = (0..MAX_ENTRIES + 10)
            .map(|i| format!("V\t{i}\thttps://x.example/{i}\n"))
            .collect();
        let entries = parse(&log);
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0].time, 10);
    }

    #[test]
    fn odd_searches_do_not_crash() {
        let terms = |q: &str| search_terms(&format!("https://www.google.com/search?q={q}"));
        assert_eq!(terms("%a\u{e9}").as_deref(), Some("%a\u{e9}"));
        assert_eq!(terms("%\u{1f600}").as_deref(), Some("%\u{1f600}"));
        assert_eq!(terms("%+1").as_deref(), Some("% 1"));
        assert_eq!(terms("100%").as_deref(), Some("100%"));
        assert_eq!(terms("%4").as_deref(), Some("%4"));
        assert_eq!(terms("a%41").as_deref(), Some("aA"));
        assert_eq!(terms("caf%C3%A9").as_deref(), Some("caf\u{e9}"));
    }
}
