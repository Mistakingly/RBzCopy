//! Saved pages, shown on the bookmarks bar. Stored as `url<TAB>title`
//! lines in bookmarks.tsv, in bar order.

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    pub url: String,
    pub title: String,
}

impl Bookmark {
    /// The bar label: the title, or the site when there is none.
    pub fn label(&self) -> &str {
        if !self.title.is_empty() {
            return &self.title;
        }
        let rest = self.url.split_once("://").map_or(&*self.url, |(_, r)| r);
        rest.trim_start_matches("www.")
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(rest)
    }
}

#[derive(Debug, Default)]
pub struct Bookmarks {
    items: Vec<Bookmark>,
    path: Option<PathBuf>,
}

impl Bookmarks {
    pub fn load() -> Self {
        let path = crate::config_dir().map(|dir| dir.join("bookmarks.tsv"));
        let items = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|text| parse(&text))
            .unwrap_or_default();
        Self { items, path }
    }

    pub fn items(&self) -> &[Bookmark] {
        &self.items
    }

    pub fn contains(&self, url: &str) -> bool {
        self.items.iter().any(|b| b.url == url)
    }

    /// Adds `url`, or removes it if it is already saved. Returns whether
    /// it is bookmarked afterwards.
    pub fn toggle(&mut self, url: &str, title: &str) -> bool {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return false;
        }
        let saved = if self.contains(url) {
            self.items.retain(|b| b.url != url);
            false
        } else {
            self.items.push(Bookmark {
                url: url.to_string(),
                title: title.to_string(),
            });
            true
        };
        self.save();
        saved
    }

    pub fn remove(&mut self, url: &str) {
        self.items.retain(|b| b.url != url);
        self.save();
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text: String = self
            .items
            .iter()
            .map(|b| format!("{}\t{}\n", clean(&b.url), clean(&b.title)))
            .collect();
        let _ = std::fs::write(path, text);
    }
}

impl Bookmarks {
    /// Adds bookmarks imported from another browser after the existing
    /// ones, skipping pages already saved. Returns how many were added.
    #[cfg_attr(not(feature = "importer"), allow(dead_code))]
    pub fn import(&mut self, items: impl IntoIterator<Item = Bookmark>) -> usize {
        let before = self.items.len();
        for item in items {
            let web = item.url.starts_with("http://") || item.url.starts_with("https://");
            if web && !self.contains(&item.url) {
                self.items.push(item);
            }
        }
        let added = self.items.len() - before;
        if added > 0 {
            self.save();
        }
        added
    }
}

fn clean(field: &str) -> String {
    field.replace(['\t', '\n', '\r'], " ")
}

fn parse(text: &str) -> Vec<Bookmark> {
    text.lines()
        .filter_map(|line| {
            let (url, title) = line.split_once('\t').unwrap_or((line, ""));
            let url = url.trim();
            (!url.is_empty()).then(|| Bookmark {
                url: url.to_string(),
                title: title.trim().to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_and_parses() {
        let mut marks = Bookmarks::default();
        assert!(marks.toggle("https://www.youtube.com/", "YouTube"));
        assert!(!marks.toggle("about:blank", ""));
        assert!(marks.contains("https://www.youtube.com/"));
        assert!(!marks.toggle("https://www.youtube.com/", "YouTube"));
        assert!(marks.items().is_empty());

        let parsed = parse("https://a.example/x\tA\nhttps://www.b.example/\n\n");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].label(), "A");
        assert_eq!(parsed[1].label(), "b.example");
    }
}
