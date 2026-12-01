//! Network ad and tracker blocking, using Brave's `adblock` engine with the
//! EasyList and EasyPrivacy filter lists.
//!
//! Lists are cached on disk and refreshed weekly in a background thread;
//! until they are ready nothing is blocked, so start-up never waits on them.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use adblock::lists::{FilterSet, ParseOptions};
use adblock::request::Request;

const LISTS: &[(&str, &str)] = &[
    ("easylist.txt", "https://easylist.to/easylist/easylist.txt"),
    (
        "easyprivacy.txt",
        "https://easylist.to/easylist/easyprivacy.txt",
    ),
];
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct Blocker {
    engine: adblock::Engine,
}

impl Blocker {
    /// Builds a blocker from filter list texts in Adblock Plus syntax.
    pub fn from_lists<'a>(lists: impl IntoIterator<Item = &'a str>) -> Self {
        let mut set = FilterSet::new(false);
        for list in lists {
            set.add_filter_list(list.to_string(), ParseOptions::default());
        }
        Self {
            engine: adblock::Engine::new_with_filter_set(set),
        }
    }

    /// Whether a request for `url`, made by a page at `source`, should be
    /// blocked. `kind` is a request type such as "script", "image" or "xhr".
    pub fn should_block(&self, url: &str, source: &str, kind: &str) -> bool {
        match Request::new(url, source, kind, "GET") {
            Ok(request) => self.engine.check_network_request(&request).should_block(),
            Err(_) => false,
        }
    }
}

static BLOCKER: OnceLock<Blocker> = OnceLock::new();
static ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turns ad and tracker blocking on or off (on by default).
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// The shared blocker, once its lists have loaded.
pub fn get() -> Option<&'static Blocker> {
    if !ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    BLOCKER.get()
}

/// Logs a blocked address when `RBZ_DEBUG` is set (used by the CI checks).
pub fn note_blocked(url: &str) {
    static DEBUG: OnceLock<bool> = OnceLock::new();
    if *DEBUG.get_or_init(|| std::env::var_os("RBZ_DEBUG").is_some()) {
        eprintln!("rbz: blocked {url}");
    }
}

/// Logs the first requests the blocker sees when `RBZ_DEBUG` is set.
pub fn note_request(context: i32, url: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    if std::env::var_os("RBZ_DEBUG").is_some() && SEEN.fetch_add(1, Ordering::Relaxed) < 40 {
        eprintln!("rbz: request {context} {url}");
    }
}

/// Loads (or downloads) the filter lists on a background thread.
pub fn start_loading() {
    std::thread::Builder::new()
        .name("rbz-adblock".into())
        .spawn(|| {
            let Some(dir) = cache_dir() else { return };
            let texts: Vec<String> = LISTS
                .iter()
                .filter_map(|(file, url)| load_list(&dir.join(file), url))
                .collect();
            if texts.is_empty() {
                eprintln!("rbz: no ad-block lists available, blocking is off");
                return;
            }
            let started = std::time::Instant::now();
            let blocker = Blocker::from_lists(texts.iter().map(String::as_str));
            eprintln!(
                "rbz: ad blocker ready ({} lists, built in {} ms)",
                texts.len(),
                started.elapsed().as_millis()
            );
            let _ = BLOCKER.set(blocker);
        })
        .ok();
}

fn cache_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
    }?;
    Some(base.join("RBz").join("filters"))
}

/// Uses the cached copy while it is fresh, otherwise downloads a new one,
/// falling back to a stale copy when offline.
fn load_list(path: &Path, url: &str) -> Option<String> {
    let cached = std::fs::read_to_string(path).ok();
    let fresh = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < MAX_AGE);
    if fresh && cached.is_some() {
        return cached;
    }
    match download(url) {
        Ok(text) => {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(path, &text);
            Some(text)
        }
        Err(err) => {
            eprintln!("rbz: could not download {url}: {err}");
            cached
        }
    }
}

/// Downloads with the system `curl` (built into Windows 10 and later, macOS
/// and most Linux systems), which keeps a TLS stack out of the binary.
fn download(url: &str) -> Result<String, String> {
    let mut command = std::process::Command::new("curl");
    command.args([
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--max-time",
        "60",
        url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::Blocker;

    fn blocker() -> Blocker {
        Blocker::from_lists([
            "||ads.example.com^\n||tracker.example.net^$third-party\n@@||ads.example.com/allowed.js",
        ])
    }

    #[test]
    fn blocks_listed_domains() {
        let b = blocker();
        assert!(b.should_block(
            "https://ads.example.com/banner.js",
            "https://news.example.org/",
            "script"
        ));
        assert!(b.should_block(
            "https://tracker.example.net/p.gif",
            "https://news.example.org/",
            "image"
        ));
    }

    #[test]
    fn allows_other_requests_and_exceptions() {
        let b = blocker();
        assert!(!b.should_block(
            "https://cdn.example.org/app.js",
            "https://news.example.org/",
            "script"
        ));
        assert!(!b.should_block(
            "https://ads.example.com/allowed.js",
            "https://news.example.org/",
            "script"
        ));
        // $third-party: allowed when the site loads its own tracker.
        assert!(!b.should_block(
            "https://tracker.example.net/p.gif",
            "https://tracker.example.net/",
            "image"
        ));
    }
}
