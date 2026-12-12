//! Engine abstraction for RBz.
//!
//! The browser shell talks to web content only through the [`Engine`] trait, so
//! the system WebView backend (wry) can later be joined by a Servo backend
//! without touching the UI code.

pub mod blocker;
mod headless;
mod url;
#[cfg(windows)]
mod windows;
mod wry_backend;

pub use headless::{HeadlessPage, RequestRules};
pub use url::{normalize_input, set_search_url};
pub use wry_backend::WryEngine;
pub use wry_backend::{js_string, webview2_user_data};

/// Keeps every file RBz writes (settings, history, the browser profile, the
/// ad-block list cache) under `dir` instead of the usual per-user folders.
/// Call it once at start-up, before any webview exists.
pub fn set_data_dir(dir: std::path::PathBuf) {
    let _ = DATA_DIR.set(dir);
}

/// The folder set with [`set_data_dir`], if any.
pub fn data_dir() -> Option<&'static std::path::Path> {
    DATA_DIR.get().map(|d| d.as_path())
}

static DATA_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// What pages are told about the browser: the languages it prefers (sent as
/// `Accept-Language` and shown in `navigator.languages`) and, if set, the
/// user agent string. Call [`set_identity`] once at start-up, before any
/// webview exists; without it the engine's defaults apply.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    /// Language tags in order of preference, such as `["et", "en"]`.
    pub languages: Vec<String>,
    pub user_agent: Option<String>,
}

pub fn set_identity(identity: Identity) {
    let _ = IDENTITY.set(identity);
}

/// The identity set with [`set_identity`], or the defaults.
pub fn identity() -> &'static Identity {
    IDENTITY.get_or_init(Identity::default)
}

static IDENTITY: std::sync::OnceLock<Identity> = std::sync::OnceLock::new();

/// A cookie to add to the browser's cookie jar (see [`WryEngine::add_cookies`]).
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
    /// `None` leaves it to the browser.
    pub same_site: Option<SameSite>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    None,
    Lax,
    Strict,
}

/// Position and size of a webview inside its parent window, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Something the engine reports back to the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    LoadStarted(String),
    LoadFinished(String),
    TitleChanged(String),
    /// The page asked to open a link in a new window (for example `target="_blank"`).
    NewWindowRequested(String),
    /// A browser shortcut (Ctrl/Cmd + key) pressed while the page had focus.
    Shortcut(String),
    /// The page changed its address without a page load (for example a
    /// video opened on YouTube or X, which are single-page apps).
    UrlChanged(String),
    /// A picture of the page, as PNG bytes, asked for with
    /// [`Engine::capture`]. Empty when the capture failed.
    Snapshot(Vec<u8>),
    /// How many matches the last [`Engine::find`] has on the page.
    FindResult(u32),
    /// A command from a browser-UI webview (see [`WryEngine::new_ui`]).
    Ui(String),
}

/// What the shell can ask any engine backend to do.
pub trait Engine {
    fn navigate(&self, url: &str);
    fn back(&self);
    fn forward(&self);
    fn reload(&self);
    /// Gives keyboard focus to the page.
    fn focus(&self);
    /// Takes keyboard focus away from the page, back to the browser chrome.
    fn focus_parent(&self);
    fn set_bounds(&self, bounds: Bounds);
    /// Shows or hides the page. Hidden pages are told they are in the
    /// background so the engine can reduce their memory use.
    fn set_visible(&self, visible: bool);
    fn current_url(&self) -> Option<String>;
    /// Finds `query` on the page and selects the next (or previous) match.
    /// `restart` starts again from the top, for a new query. An empty query
    /// clears the selection. Reports [`EngineEvent::FindResult`].
    fn find(&self, query: &str, backwards: bool, restart: bool);
    /// Sets the page zoom (1.0 is 100%).
    fn set_zoom(&self, factor: f64);
    /// Pauses any audio or video playing on the page.
    fn pause_media(&self);
    /// Asks for a picture of the page, delivered later as
    /// [`EngineEvent::Snapshot`]. Returns false when the backend cannot
    /// take one, in which case no event follows.
    fn capture(&self) -> bool;
}

/// Prepares the platform toolkit the engine needs. Call once on the main
/// thread before creating any engine.
pub fn init_platform() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        gtk::init().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Processes pending platform toolkit events without blocking.
///
/// On Linux, WebKitGTK runs on the GTK main loop, which the iced/winit event
/// loop does not drive, so the shell calls this regularly. On other platforms
/// the webview shares the OS event loop and this does nothing.
pub fn pump_platform() {
    #[cfg(target_os = "linux")]
    {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
    }
}

/// Whether [`pump_platform`] has work to do on this platform.
pub const NEEDS_PUMP: bool = cfg!(target_os = "linux");
