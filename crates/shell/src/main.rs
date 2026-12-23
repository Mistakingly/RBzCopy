//! RBz: a lightweight, Zen-style browser shell written in Rust.
//!
//! The window is a vertical sidebar (navigation, address bar, tabs) next to
//! the page. Pages are rendered by the engine (see `rbz-engine`), one webview
//! per tab; this crate only draws the browser chrome.

// Release builds on Windows open without a console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod api;
mod bookmarks;
mod favicon;
mod history;
mod icons;
#[cfg(feature = "importer")]
mod import;
#[cfg(not(feature = "importer"))]
#[path = "import_off.rs"]
mod import;
mod instance;
mod omnibox;
mod session;
mod settings;
mod toolbar;
mod zoom;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use iced::futures::{Stream, StreamExt};
use iced::keyboard::{self, key};
use iced::widget::text::Wrapping;
use iced::widget::{
    button, column, container, mouse_area, row, scrollable, stack, text, text_input,
};
use iced::window::{self, Window};
use iced::{
    Background, Border, Color, Element, Event, Length, Size, Subscription, Task, Theme, mouse,
};
use raw_window_handle::{HandleError, HasWindowHandle, WindowHandle};
use rbz_engine::{Bounds, Engine, EngineEvent, HeadlessPage, WryEngine, normalize_input};

const SIDEBAR_WIDTH: f32 = 260.0;
/// Gap around the page, so it sits on the sidebar background like a card.
const PAGE_MARGIN: f32 = 8.0;
const INITIAL_SIZE: Size = Size::new(1280.0, 800.0);
/// Webviews kept alive at once. Older background tabs are unloaded and
/// reload from their URL when selected again.
const MAX_LIVE_TABS: usize = 5;
/// Pinned tiles per row, and their height.
const PIN_COLUMNS: usize = 3;
const PIN_TILE_HEIGHT: f32 = 44.0;
/// Height of the top toolbar (window buttons, navigation, bookmarks).
const TOOLBAR_HEIGHT: f32 = 40.0;
const ADDRESS_ID: &str = "address";
const COMMAND_ID: &str = "command";
const FIND_ID: &str = "find";
/// Window and taskbar icon: 64x64 raw RGBA made from assets/icon.png.
const ICON_RGBA: &[u8] = include_bytes!("../../../assets/icon-64.rgba");
const ICON_SIZE: u32 = 64;

type TabId = u64;
/// Events from the toolbar webview carry this id.
const TOOLBAR_ID: TabId = TabId::MAX;
/// How long the toolbar takes to slide in or out.
const TOOLBAR_SLIDE: Duration = Duration::from_millis(150);
/// In compact mode, how long the toolbar waits for the mouse to come onto
/// it after the top edge showed it.
const TOOLBAR_GRACE: Duration = Duration::from_millis(900);

thread_local! {
    // Webviews are not `Send`, so they live on the main (UI) thread, which is
    // where iced runs both `update` and `window::run` callbacks.
    static ENGINES: RefCell<HashMap<TabId, WryEngine>> = RefCell::new(HashMap::new());
    static TOOLBAR: RefCell<Option<WryEngine>> = const { RefCell::new(None) };
    // Out-of-sight pages opened through the local API, by job id.
    static API_PAGES: RefCell<HashMap<u64, ApiPage>> = RefCell::new(HashMap::new());
}

/// A page opened through the local API.
struct ApiPage {
    page: HeadlessPage,
    /// The job running in the page; `None` while a kept page waits for its
    /// next request.
    job: Option<std::sync::Arc<api::Job>>,
    /// The page stays open after its job (`keep`).
    keep: bool,
    /// Still loading for its first job: the script runs once it is ready.
    loading: bool,
    /// Counts runs of a script in the page, to match their answers.
    attempt: u32,
    /// Whether the script is run as a function body rather than an expression.
    as_body: bool,
    /// The main document's HTTP status, from the last navigation.
    status: Option<u16>,
    /// The page's driver script runs in the current document.
    alive: bool,
    /// Shown in the window so someone can pass a bot check.
    shown: bool,
}

/// Where API pages sit: far outside the window, but "visible", so they
/// render and run their timers at full speed while nobody can see them.
const API_PAGE_BOUNDS: Bounds = Bounds {
    x: -20_000.0,
    y: 0.0,
    width: 1280.0,
    height: 900.0,
};

/// Whether RBz was started with `--headless`: no window, only the API.
fn headless_flag() -> bool {
    std::env::args().any(|a| a == "--headless")
}

/// The value of a command-line option, given as `--name value` or
/// `--name=value`.
fn arg_value(name: &str) -> Option<String> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == name {
            return args.next();
        }
        if let Some(value) = arg
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value.to_string());
        }
    }
    None
}

fn url_args() -> Vec<String> {
    std::env::args()
        .skip(1)
        .filter(|a| a.starts_with("http://") || a.starts_with("https://"))
        .collect()
}

/// Tells a program that started RBz (and reads its stdout) why it stops,
/// then exits with `code`.
fn fail_startup(code: &str, message: &str, exit_code: i32) -> ! {
    eprintln!("rbz: {message}");
    println!(
        "{}",
        serde_json::json!({"event": "error", "code": code, "error": message})
    );
    std::process::exit(exit_code);
}

/// `--data-dir PATH` (or RBZ_DATA_DIR): keep settings, history, the API
/// token and the browser profile in that folder, apart from the normal RBz.
fn use_data_dir() {
    let Some(dir) = arg_value("--data-dir").or_else(|| {
        std::env::var("RBZ_DATA_DIR")
            .ok()
            .filter(|d| !d.trim().is_empty())
    }) else {
        return;
    };
    let dir = std::path::absolute(dir.trim()).unwrap_or_else(|_| dir.trim().into());
    if let Err(err) = std::fs::create_dir_all(&dir) {
        fail_startup(
            "data_dir",
            &format!("could not create the data folder {}: {err}", dir.display()),
            1,
        );
    }
    rbz_engine::set_data_dir(dir);
}

fn use_identity() {
    let from = |flag: &str, var: &str| {
        arg_value(flag)
            .or_else(|| std::env::var(var).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let languages: Vec<String> = from("--lang", "RBZ_LANG")
        .map(|v| {
            v.split([',', ':', ' '])
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    rbz_engine::set_identity(rbz_engine::Identity {
        languages,
        user_agent: from("--user-agent", "RBZ_USER_AGENT"),
    });
}

/// `--parent-pid PID`: quit when that process ends, so a program that runs
/// RBz in the background doesn't leave it behind if it crashes.
fn watch_parent() {
    let Some(pid) = arg_value("--parent-pid").and_then(|p| p.trim().parse::<u32>().ok()) else {
        return;
    };
    std::thread::spawn(move || {
        wait_for_exit(pid);
        eprintln!("rbz: parent process {pid} is gone; quitting");
        api::send(api::Call::Quit);
        // In case the UI thread can't quit cleanly.
        std::thread::sleep(Duration::from_secs(5));
        std::process::exit(0);
    });
}

/// Returns once process `pid` has ended (or at once if it doesn't exist).
#[cfg(windows)]
fn wait_for_exit(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: plain Win32 calls on a handle this function owns.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return;
        };
        WaitForSingleObject(process, INFINITE);
        let _ = CloseHandle(process);
    }
}

#[cfg(not(windows))]
fn wait_for_exit(pid: u32) {
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    while alive() {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn api_calls() -> impl Stream<Item = Message> {
    api::calls().map(Message::Api)
}

fn with_toolbar(f: impl FnOnce(&WryEngine)) {
    TOOLBAR.with_borrow(|toolbar| {
        if let Some(toolbar) = toolbar {
            f(toolbar);
        }
    });
}

fn with_engine(id: TabId, f: impl FnOnce(&WryEngine)) {
    ENGINES.with_borrow(|engines| {
        if let Some(engine) = engines.get(&id) {
            f(engine);
        }
    });
}

/// Engine events travel from webview callbacks to the iced runtime through
/// this channel, so the UI only updates (and redraws) when something happens.
struct EventChannel {
    tx: UnboundedSender<(TabId, EngineEvent)>,
    rx: Mutex<Option<UnboundedReceiver<(TabId, EngineEvent)>>>,
}

fn event_channel() -> &'static EventChannel {
    static CHANNEL: OnceLock<EventChannel> = OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = unbounded();
        EventChannel {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    })
}

fn engine_events() -> impl Stream<Item = Message> {
    let rx = event_channel().rx.lock().ok().and_then(|mut rx| rx.take());
    iced::futures::stream::iter(rx)
        .flatten()
        .map(|(id, event)| Message::Engine(id, event))
}

fn opened_again() -> impl Stream<Item = Message> {
    instance::requests().map(Message::OpenedAgain)
}

fn main() -> iced::Result {
    use_identity();
    use_data_dir();
    watch_parent();
    prefer_x11();
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
        fail_startup(
            "no_display",
            "no X display: RBz needs one even with --headless; run it under Xvfb (xvfb-run -a rbz --headless) or set DISPLAY",
            1,
        );
    }
    if let Err(err) = rbz_engine::init_platform() {
        fail_startup(
            "platform",
            &format!("could not initialise the platform toolkit: {err}"),
            1,
        );
    }
    // A headless RBz only serves the API and never touches the saved tabs.
    if !headless_flag() {
        match instance::claim(&url_args()) {
            instance::Claim::First => {}
            instance::Claim::HandedOver => return Ok(()),
            instance::Claim::Refused => session::turn_off(),
        }
    }
    rbz_engine::blocker::start_loading();

    iced::application(Browser::new, Browser::update, Browser::view)
        .title(Browser::title)
        .subscription(Browser::subscription)
        .theme(Theme::Dark)
        .window(window::Settings {
            size: INITIAL_SIZE,
            // No system title bar: the sidebar has its own window buttons
            // and drag area, like other browsers.
            decorations: false,
            // A headless RBz only serves the API, out of sight.
            visible: !headless_flag(),
            icon: window::icon::from_rgba(ICON_RGBA.to_vec(), ICON_SIZE, ICON_SIZE).ok(),
            ..window::Settings::default()
        })
        .run()
}

/// Where RBz keeps its settings and session.
fn config_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Some(dir) = rbz_engine::data_dir() {
        return Some(dir.to_path_buf());
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }?;
    Some(base.join("RBz"))
}

/// wry can only embed a child webview into an X11 window on Linux, so run
/// through XWayland when a Wayland session is detected.
fn prefer_x11() {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        // SAFETY: called at the very start of `main`, before any other thread exists.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") }; // needs a GPU; crashes the window under Xvfb
    }
    #[cfg(target_os = "linux")]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        // SAFETY: called at the very start of `main`, before any other thread exists.
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::set_var("GDK_BACKEND", "x11");
        }
    }
}

#[derive(Debug)]
struct Tab {
    id: TabId,
    title: String,
    url: String,
    loading: bool,
    /// Pinned tabs sit at the top, are never closed or unloaded
    /// automatically, and come back after a restart.
    pinned: bool,
    /// When the tab was last selected, for unloading the oldest ones.
    last_active: u64,
}

impl Tab {
    fn label(&self) -> &str {
        if !self.title.is_empty() {
            &self.title
        } else if self.url.is_empty() || self.url == "about:blank" {
            "New tab"
        } else {
            &self.url
        }
    }
}

#[derive(Debug, Default)]
struct Browser {
    window: Option<window::Id>,
    size: Size,
    tabs: Vec<Tab>,
    active: TabId,
    next_id: TabId,
    clock: u64,
    address: String,
    error: Option<String>,
    /// The tab whose right-click menu is open.
    menu: Option<TabId>,
    history: history::History,
    /// Whether the sidebar shows history instead of tabs.
    show_history: bool,
    history_query: String,
    /// Set while the sidebar address bar is being edited.
    editing: Option<omnibox::Omnibox>,
    /// The centered command bar (Ctrl+T), when open. Enter opens a new tab.
    command: Option<omnibox::Omnibox>,
    /// A picture of the page shown dimmed behind the command bar, since the
    /// real page has to be hidden for the bar to be drawn over it.
    snapshot: Option<iced::widget::image::Handle>,
    /// Site icons by host, and the hosts already asked for.
    favicons: HashMap<String, iced::widget::image::Handle>,
    favicon_requested: std::collections::HashSet<String>,
    /// The pinned tile under the mouse, which shows its − button.
    hovered_pin: Option<TabId>,
    zoom: zoom::Zoom,
    /// Addresses of closed tabs, most recent last, for Ctrl+Shift+T.
    closed: Vec<String>,
    /// The find-in-page bar (Ctrl+F), when open.
    find: Option<FindBar>,
    settings: settings::Settings,
    /// Whether the sidebar shows settings instead of tabs.
    show_settings: bool,
    /// Settings › Import from another browser, when open.
    import: Option<import::Panel>,
    /// Briefly true after Copy link, to show a check mark.
    copied: bool,
    bookmarks: bookmarks::Bookmarks,
    /// The ⋯ menu or the bookmarks list, when open.
    overlay: Option<Overlay>,
    /// Whether the mouse is over the top edge or the toolbar, which shows
    /// the toolbar in compact mode.
    toolbar_hover: bool,
    /// When the top edge showed the toolbar, until the mouse comes onto it.
    hover_since: Option<Instant>,
    /// How far the toolbar has slid down, from 0 (hidden) to 1 (shown),
    /// and the slide in progress: when it started and where from.
    toolbar_pos: f32,
    slide: Option<(Instant, f32)>,
    /// What the toolbar was last told to show; None until it has loaded.
    toolbar_state: Option<toolbar::State>,
    hide_sidebar: bool,
    /// Started with `--headless`: no window, tabs or toolbar, only the API.
    headless: bool,
    /// API jobs that arrived before the window was ready.
    api_waiting: Vec<std::sync::Arc<api::Job>>,
    /// The port the API listens on, once it does.
    api_port: Option<u16>,
    /// API pages shown for a bot check right now.
    api_shown: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overlay {
    AppMenu,
    Bookmarks,
}

#[derive(Debug, Default)]
struct FindBar {
    query: String,
    /// Matches on the page, and which one is selected (from 1).
    count: u32,
    index: u32,
}

#[derive(Debug, Clone)]
enum Message {
    WindowReady(Option<window::Id>),
    /// RBz was started again, with these addresses to open.
    OpenedAgain(Vec<String>),
    WebviewCreated(TabId, Result<(), String>),
    Resized(window::Id, Size),
    AddressChanged(String),
    Go,
    Back,
    Forward,
    Reload,
    /// The ✕ shown in place of Reload while a page loads.
    Stop,
    NewTab,
    SelectTab(TabId),
    CloseTab(TabId),
    CloseActiveTab,
    /// The − / ✕ button on a tab: unloads a loaded tab, closes an unloaded one.
    TabButton(TabId),
    UnloadTab(TabId),
    TogglePin(TabId),
    ReloadTab(TabId),
    OpenMenu(TabId),
    CloseMenu,
    ToggleHistory,
    HistoryQuery(String),
    OpenFromHistory(String),
    ClearHistory,
    FocusAddress,
    /// Whether the address bar has keyboard focus, checked after a click.
    AddressFocused(bool),
    CommandChanged(String),
    CommandSubmit,
    CloseCommand,
    MoveSelection(i32),
    OpenSuggestion {
        url: String,
        new_tab: bool,
    },
    Noop,
    ChromeClicked,
    Favicon(String, Option<Vec<u8>>),
    /// Closes every tab that isn't pinned, like Zen's Clear.
    ClearTabs,
    HoverPin(Option<TabId>),
    Zoom(zoom::Step),
    /// Reopens the most recently closed tab (Ctrl+Shift+T).
    ReopenClosed,
    /// Moves to the next (1) or previous (-1) tab (Ctrl+Tab).
    CycleTab(i32),
    /// Ctrl+1..8 picks that tab, Ctrl+9 the last one.
    SelectIndex(usize),
    ToggleSettings,
    SetSearch(settings::SearchEngine),
    HomeChanged(String),
    SetBlockAds(bool),
    SetPauseVideo(bool),
    ResetAllZoom,
    CopyLink,
    CopiedDone,
    WindowDrag,
    WindowMinimize,
    WindowMaximize,
    WindowClose,
    WindowResize(window::Direction),
    ToolbarHover(bool),
    ToolbarCreated(Result<(), String>),
    /// A frame of the toolbar sliding in or out.
    ToolbarFrame,
    ToggleSidebar,
    OpenOverlay(Overlay),
    CloseOverlay,
    /// Adds or removes the current page from bookmarks.
    ToggleBookmark,
    OpenBookmark(String),
    RemoveBookmark(String),
    SetCompactToolbar(bool),
    OpenFind,
    FindChanged(String),
    /// Next match, or the previous one when true.
    FindNext(bool),
    CloseFind,
    Engine(TabId, EngineEvent),
    PumpPlatform,
    /// Something for the local API (see `api.rs`).
    Api(api::Call),
    ApiPageCreated(u64, Result<(), String>),
    SetApi(bool),
    CopyApiToken,
    Import(import::Msg),
}

impl Browser {
    fn new() -> (Self, Task<Message>) {
        let mut browser = Self {
            size: INITIAL_SIZE,
            ..Self::default()
        };
        browser.history = history::History::load();
        browser.zoom = zoom::Zoom::load();
        browser.settings = settings::Settings::load();
        browser.bookmarks = bookmarks::Bookmarks::load();
        browser.apply_settings();
        // Before any webview exists, while the password store is free.
        import::apply_pending_logins();
        browser.headless = headless_flag();
        let api_on =
            browser.headless || browser.settings.api || std::env::args().any(|a| a == "--api");
        if api_on {
            match api::set_enabled(true, browser.headless) {
                Ok(port) => browser.api_port = Some(port),
                // A headless RBz is only there for the API: a program that
                // started it must not end up talking to another RBz.
                Err(err) if browser.headless => fail_startup(
                    "port_in_use",
                    &format!(
                        "{err}; is another RBz (or another program) using this port? Use --api-port to pick another, or 0 for any free one"
                    ),
                    2,
                ),
                Err(err) => eprintln!("rbz: API {err}"),
            }
        }
        // Restore the last session: tabs come back unloaded, except the one
        // that was active, which loads once the window is ready.
        let mut active = None;
        for saved in session::load() {
            let id = browser.add_tab(saved.url);
            if let Some(tab) = browser.tab_mut(id) {
                tab.title = saved.title;
                tab.pinned = saved.pinned;
            }
            if saved.active {
                active = Some(id);
            }
        }
        if !browser.headless {
            for url in url_args() {
                let id = match browser.tabs.iter().find(|t| t.url == url) {
                    Some(tab) => tab.id,
                    None => browser.add_tab(url),
                };
                active = Some(id);
            }
        }
        browser.tabs.sort_by_key(|t| !t.pinned);
        browser.active = match (active, browser.tabs.first()) {
            (Some(id), _) => id,
            (None, Some(first)) => first.id,
            (None, None) => browser.add_tab(browser.settings.home.clone()),
        };
        (browser, window::oldest().map(Message::WindowReady))
    }

    fn title(&self) -> String {
        match self.active_tab() {
            Some(tab) if !tab.title.is_empty() => format!("{} - RBz", tab.title),
            _ => "RBz".to_string(),
        }
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == self.active)
    }

    fn tab_mut(&mut self, id: TabId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn page_bounds(&self) -> Bounds {
        let left = self.left_inset();
        let top = self.top_inset();
        Bounds {
            x: f64::from(left),
            y: f64::from(top),
            width: f64::from((self.size.width - left - PAGE_MARGIN).max(1.0)),
            height: f64::from((self.size.height - top - PAGE_MARGIN).max(1.0)),
        }
    }

    /// The toolbar is always shown, or in compact mode only while the
    /// mouse is at the top of the window or one of its menus is open.
    fn toolbar_shown(&self) -> bool {
        !self.settings.compact_toolbar || self.toolbar_hover || self.overlay.is_some()
    }

    /// In compact mode the toolbar slides over the page, so the page does
    /// not move; otherwise the page sits below it.
    fn top_inset(&self) -> f32 {
        if self.settings.compact_toolbar {
            PAGE_MARGIN
        } else {
            TOOLBAR_HEIGHT
        }
    }

    /// Puts the toolbar where its slide has got to.
    fn place_toolbar(&self) {
        let pos = self.toolbar_pos;
        // Over the page only; the sidebar has its own buttons.
        let left = if self.hide_sidebar {
            0.0
        } else {
            SIDEBAR_WIDTH
        };
        let bounds = Bounds {
            x: f64::from(left),
            y: f64::from(TOOLBAR_HEIGHT * (pos - 1.0)),
            width: f64::from((self.size.width - left).max(1.0)),
            height: f64::from(TOOLBAR_HEIGHT),
        };
        with_toolbar(|t| {
            t.set_bounds(bounds);
            t.set_visible(pos > 0.0);
        });
    }

    /// Starts the toolbar sliding if it should be shown or hidden, and sends
    /// it what changed. Runs after every message.
    fn sync_toolbar(&mut self) {
        if let Some(since) = self.hover_since
            && self.toolbar_hover
            && since.elapsed() > TOOLBAR_GRACE
        {
            // The mouse touched the top edge but never came onto the bar.
            self.toolbar_hover = false;
            self.hover_since = None;
        }
        let target = if self.toolbar_shown() { 1.0 } else { 0.0 };
        match self.slide {
            Some((start, from)) => {
                let t = (start.elapsed().as_secs_f32() / TOOLBAR_SLIDE.as_secs_f32()).min(1.0);
                let to = if from < target || (from == target && target == 1.0) {
                    1.0
                } else {
                    0.0
                };
                if to != target {
                    // Turned around half way.
                    self.slide = Some((Instant::now(), self.toolbar_pos));
                } else {
                    // Ease out: quick at first, settling gently.
                    let eased = 1.0 - (1.0 - t).powi(3);
                    self.toolbar_pos = from + (to - from) * eased;
                    if t >= 1.0 {
                        self.toolbar_pos = to;
                        self.slide = None;
                    }
                }
                self.place_toolbar();
            }
            None if self.toolbar_pos != target => {
                if self.settings.compact_toolbar || self.toolbar_pos != 0.0 {
                    self.slide = Some((Instant::now(), self.toolbar_pos));
                    if target > 0.0 {
                        with_toolbar(|t| t.bring_to_front());
                    }
                } else {
                    // Switching compact mode off: no need to animate.
                    self.toolbar_pos = target;
                    self.place_toolbar();
                }
            }
            None => {}
        }

        let Some(sent) = &self.toolbar_state else {
            return;
        };
        let state = toolbar::State {
            loading: self.active_tab().is_some_and(|t| t.loading),
            nav: self.hide_sidebar,
            menu_open: self.overlay == Some(Overlay::AppMenu),
            list_open: self.overlay == Some(Overlay::Bookmarks),
            bookmarks: self
                .bookmarks
                .items()
                .iter()
                .take(40)
                .map(|m| {
                    (
                        m.url.clone(),
                        m.label().to_string(),
                        site(&m.url).to_string(),
                    )
                })
                .collect(),
        };
        if *sent != state {
            with_toolbar(|t| t.run_script(&state.script()));
            self.toolbar_state = Some(state);
        }
    }

    fn create_toolbar(&self) -> Task<Message> {
        let Some(window) = self.window else {
            return Task::none();
        };
        let bounds = Bounds {
            x: 0.0,
            y: -f64::from(TOOLBAR_HEIGHT),
            width: f64::from(self.size.width),
            height: f64::from(TOOLBAR_HEIGHT),
        };
        window::run(window, move |window| {
            let tx = event_channel().tx.clone();
            let view = WryEngine::new_ui(
                &Parent(window),
                &toolbar::html(),
                bounds,
                toolbar::BACKGROUND,
                move |event| {
                    let _ = tx.unbounded_send((TOOLBAR_ID, event));
                },
            )?;
            TOOLBAR.with_borrow_mut(|t| *t = Some(view));
            Ok(())
        })
        .map(Message::ToolbarCreated)
    }

    /// A command from a toolbar button.
    fn toolbar_command(&mut self, command: &str) -> Task<Message> {
        let message = match command {
            "ready" => {
                // Send everything again now that it can be shown.
                self.toolbar_state = Some(toolbar::State {
                    loading: true,
                    menu_open: true,
                    ..toolbar::State::default()
                });
                return Task::none();
            }
            "enter" => {
                self.toolbar_hover = true;
                self.hover_since = None;
                return Task::none();
            }
            "leave" => {
                self.toolbar_hover = false;
                self.hover_since = None;
                return Task::none();
            }
            "menu" => Message::OpenOverlay(Overlay::AppMenu),
            "bookmarks" => Message::OpenOverlay(Overlay::Bookmarks),
            "sidebar" => Message::ToggleSidebar,
            "back" => Message::Back,
            "forward" => Message::Forward,
            "reload" => Message::Reload,
            "stop" => Message::Stop,
            "drag" => Message::WindowDrag,
            "min" => Message::WindowMinimize,
            "max" => Message::WindowMaximize,
            "close" => Message::WindowClose,
            other => match other
                .strip_prefix("open:")
                .and_then(|n| n.parse::<usize>().ok())
                .and_then(|n| self.bookmarks.items().get(n))
            {
                Some(mark) => Message::OpenBookmark(mark.url.clone()),
                None => return Task::none(),
            },
        };
        self.handle(message)
    }

    fn left_inset(&self) -> f32 {
        if self.hide_sidebar {
            PAGE_MARGIN
        } else {
            SIDEBAR_WIDTH
        }
    }

    /// Moves the page to fit around the toolbar and sidebar.
    fn relayout(&self) {
        let bounds = self.page_bounds();
        with_engine(self.active, |e| e.set_bounds(bounds));
        self.place_toolbar();
    }

    /// Whether something is drawn where the page is, so the page has to be
    /// swapped for a picture of itself.
    fn page_covered(&self) -> bool {
        self.command.is_some()
            || self.overlay == Some(Overlay::Bookmarks)
            || (self.overlay == Some(Overlay::AppMenu) && self.hide_sidebar)
    }

    fn cover_page(&mut self) {
        self.snapshot = None;
        // Take a picture of the page first where the engine can, so it
        // stays visible (dimmed) behind; it is hidden once that arrives.
        with_engine(self.active, |e| {
            e.focus_parent();
            if !e.capture() {
                e.set_visible(false);
            }
        });
    }

    fn uncover_page(&mut self) {
        if !self.page_covered() {
            self.snapshot = None;
            with_engine(self.active, |e| e.set_visible(true));
        }
    }

    fn close_overlay(&mut self) {
        if self.overlay.take().is_some() {
            self.uncover_page();
            self.relayout();
        }
    }

    /// Adds a tab without loading it; returns its id.
    fn add_tab(&mut self, url: String) -> TabId {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            title: String::new(),
            url,
            loading: false,
            pinned: false,
            last_active: 0,
        });
        id
    }

    /// RBz was started again while this one is open: shows this window and
    /// opens the addresses the other one was given.
    fn opened_again(&mut self, urls: Vec<String>) -> Task<Message> {
        self.close_overlay();
        if !urls.is_empty() && self.command.take().is_some() {
            self.uncover_page();
        }
        let mut tasks = Vec::new();
        for url in urls {
            tasks.push(match self.tabs.iter().find(|t| t.url == url) {
                Some(tab) => self.activate(tab.id),
                None => self.open_tab(url),
            });
        }
        if let Some(window) = self.window {
            tasks.push(window::minimize(window, false).chain(window::gain_focus(window)));
        }
        Task::batch(tasks)
    }

    fn open_tab(&mut self, url: String) -> Task<Message> {
        let id = self.add_tab(url);
        self.activate(id)
    }

    /// Shows the given tab, creating its webview if it has none.
    fn activate(&mut self, id: TabId) -> Task<Message> {
        let task = self.show_tab(id);
        self.save_session();
        task
    }

    fn show_tab(&mut self, id: TabId) -> Task<Message> {
        self.clock += 1;
        let clock = self.clock;
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        tab.last_active = clock;
        let url = tab.url.clone();
        let previous = std::mem::replace(&mut self.active, id);
        if previous != id {
            // Leaving a tab stops its videos (YouTube keeps playing).
            if self.settings.pause_background_video {
                with_engine(previous, |e| e.pause_media());
            }
        }
        self.address = url.clone();

        let bounds = self.page_bounds();
        let live = ENGINES.with_borrow(|engines| {
            for (other, engine) in engines {
                engine.set_visible(*other == id);
            }
            if let Some(engine) = engines.get(&id) {
                engine.set_bounds(bounds);
                true
            } else {
                false
            }
        });
        if live {
            return Task::none();
        }

        let Some(window) = self.window else {
            return Task::none(); // created once the window is ready
        };
        window::run(window, move |window| {
            let tx = event_channel().tx.clone();
            let engine = WryEngine::new(&Parent(window), &url, bounds, move |event| {
                let _ = tx.unbounded_send((id, event));
            })?;
            ENGINES.with_borrow_mut(|engines| engines.insert(id, engine));
            Ok(())
        })
        .map(move |result| Message::WebviewCreated(id, result))
    }

    /// Drops the webviews of the least recently used background tabs, so
    /// at most `MAX_LIVE_TABS` pages stay in memory. Pinned tabs count too,
    /// and are unloaded only after every other background tab.
    fn unload_old_tabs(&mut self) {
        ENGINES.with_borrow_mut(|engines| {
            while engines.len() > MAX_LIVE_TABS {
                let oldest = self
                    .tabs
                    .iter()
                    .filter(|t| t.id != self.active && engines.contains_key(&t.id))
                    .min_by_key(|t| (t.pinned, t.last_active))
                    .map(|t| t.id);
                match oldest {
                    Some(id) => {
                        engines.remove(&id);
                    }
                    None => break,
                }
            }
        });
    }

    fn is_loaded(id: TabId) -> bool {
        ENGINES.with_borrow(|engines| engines.contains_key(&id))
    }

    /// Frees a tab's webview but keeps the tab, like Zen's "Unload".
    fn unload_tab(&mut self, id: TabId) -> Task<Message> {
        ENGINES.with_borrow_mut(|engines| engines.remove(&id));
        if let Some(tab) = self.tab_mut(id) {
            tab.loading = false;
        }
        if id != self.active {
            return Task::none();
        }
        // Move to the nearest loaded tab, so the page area is not left empty.
        let index = self.tabs.iter().position(|t| t.id == id).unwrap_or(0);
        let next = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.id != id && Self::is_loaded(t.id))
            .min_by_key(|(i, _)| i.abs_diff(index))
            .map(|(_, t)| t.id);
        match next {
            Some(next) => self.activate(next),
            None => Task::none(),
        }
    }

    fn save_session(&self) {
        if self.headless {
            return; // leave the real browser's session alone
        }
        let tabs: Vec<session::SavedTab> = self
            .tabs
            .iter()
            .filter(|t| !t.url.is_empty() && t.url != "about:blank")
            .map(|t| session::SavedTab {
                url: t.url.clone(),
                title: t.title.clone(),
                pinned: t.pinned,
                active: t.id == self.active,
            })
            .collect();
        session::save(&tabs);
    }

    fn apply_settings(&self) {
        rbz_engine::set_search_url(self.settings.search.url());
        rbz_engine::blocker::set_enabled(self.settings.block_ads);
    }

    fn save_settings(&self) {
        self.apply_settings();
        self.settings.save();
    }

    fn close_find(&mut self) {
        if self.find.take().is_some() {
            with_engine(self.active, |e| e.find("", false, true));
        }
    }

    fn remember_closed(&mut self, url: String) {
        if url.is_empty() || url == "about:blank" {
            return;
        }
        self.closed.push(url);
        if self.closed.len() > 25 {
            self.closed.remove(0);
        }
    }

    /// Applies the remembered zoom for the page a tab shows.
    fn apply_zoom(&self, id: TabId, url: &str) {
        let level = self.zoom.level(site(url));
        with_engine(id, |e| e.set_zoom(level));
    }

    fn clear_tabs(&mut self) -> Task<Message> {
        self.menu = None;
        let active_cleared = self.tabs.iter().any(|t| t.id == self.active && !t.pinned);
        let cleared: Vec<TabId> = self
            .tabs
            .iter()
            .filter(|t| !t.pinned)
            .map(|t| t.id)
            .collect();
        ENGINES.with_borrow_mut(|engines| {
            for id in &cleared {
                engines.remove(id);
            }
        });
        let urls: Vec<String> = self
            .tabs
            .iter()
            .filter(|t| !t.pinned)
            .map(|t| t.url.clone())
            .collect();
        for url in urls {
            self.remember_closed(url);
        }
        self.tabs.retain(|t| t.pinned);
        self.save_session();
        match self.tabs.first().map(|t| t.id) {
            None => self.open_tab(self.settings.home.clone()),
            Some(first) if active_cleared => self.activate(first),
            Some(_) => Task::none(),
        }
    }

    fn close_tab(&mut self, id: TabId) -> Task<Message> {
        let Some(index) = self.tabs.iter().position(|t| t.id == id) else {
            return Task::none();
        };
        if self.tabs[index].pinned {
            // Pinned tabs stay; closing one only unloads it.
            return self.unload_tab(id);
        }
        let tab = self.tabs.remove(index);
        self.remember_closed(tab.url);
        ENGINES.with_borrow_mut(|engines| engines.remove(&id));
        self.save_session();

        if self.tabs.is_empty() {
            return self.open_tab(self.settings.home.clone());
        }
        if id == self.active {
            let next = self.tabs[index.min(self.tabs.len() - 1)].id;
            return self.activate(next);
        }
        Task::none()
    }

    /// Handles a message for the local API.
    fn api_call(&mut self, call: api::Call) -> Task<Message> {
        match call {
            api::Call::Open(job) => {
                if self.window.is_none() {
                    self.api_waiting.push(job);
                    return Task::none();
                }
                return self.open_api_page(job);
            }
            api::Call::Run(job) => {
                let missing = API_PAGES.with_borrow_mut(|pages| {
                    let Some(page) = pages.get_mut(&job.page) else {
                        return true;
                    };
                    page.page.set_rules(job.request.rules);
                    page.page.run_script(&job.request.output_flags());
                    page.job = Some(job.clone());
                    page.loading = false;
                    page.as_body = false;
                    false
                });
                if missing {
                    job.answer(api::error("no_page", "the kept page is gone"));
                } else {
                    run_api_script(job.page, None);
                }
            }
            api::Call::Close(id) => {
                self.api_waiting.retain(|job| job.page != id);
                if let Some(page) = API_PAGES.with_borrow_mut(|pages| pages.remove(&id)) {
                    if let Some(job) = &page.job {
                        job.answer(api::error("canceled", "the page was closed"));
                    }
                    if page.shown {
                        return self.hide_api_page(None);
                    }
                }
            }
            api::Call::Quit => return iced::exit(),
            api::Call::Page(id, text) => return self.api_page_message(id, &text),
        }
        Task::none()
    }

    /// The job of page `id` when the page failed to open, dropping the page.
    fn api_waiting_for_page(&mut self, id: u64) -> Option<std::sync::Arc<api::Job>> {
        API_PAGES
            .with_borrow_mut(|pages| pages.remove(&id))
            .and_then(|page| page.job)
    }

    /// Handles what an API page's driver (or its navigation events) said.
    fn api_page_message(&mut self, id: u64, text: &str) -> Task<Message> {
        let message: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        let kind = message.get("t").and_then(|t| t.as_str()).unwrap_or("");
        let run = message
            .get("run")
            .and_then(|r| r.as_u64())
            .map(|r| r as u32);
        match kind {
            "alive" => {
                with_api_page(id, |page| page.alive = true);
            }
            "navstart" => {
                // A script running in the page dies with its document, so
                // its answer would never come.
                let interrupted = with_api_page(id, |page| {
                    page.alive = false;
                    page.status = None;
                    !page.loading && page.job.is_some()
                });
                if interrupted == Some(true) {
                    return self.end_api_page(
                        id,
                        api::error(
                            "navigation",
                            "the page navigated away while the script ran (the site may have reloaded or shown a bot check)",
                        ),
                    );
                }
            }
            "navdone" => {
                let ok = message.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                let status = message
                    .get("status")
                    .and_then(|v| v.as_u64())
                    .filter(|s| *s > 0)
                    .map(|s| s as u16);
                let error = message.get("error").and_then(|v| v.as_str()).unwrap_or("");
                let loading = with_api_page(id, |page| {
                    if status.is_some() {
                        page.status = status;
                    }
                    page.loading
                })
                .unwrap_or(false);
                if ok || !loading || error == "canceled" {
                    return Task::none();
                }
                match status {
                    // No answer from the server at all.
                    None => {
                        return self.end_api_page(
                            id,
                            api::error("navigation", format!("could not load the page: {error}")),
                        );
                    }
                    // An HTTP error. If the server sent a page, the driver
                    // runs in it and answers; if not, the engine shows its
                    // own error page, where nothing answers.
                    Some(_) => {
                        std::thread::spawn(move || {
                            std::thread::sleep(Duration::from_millis(1500));
                            api::send(api::Call::Page(id, r#"{"t":"navcheck"}"#.into()));
                        });
                    }
                }
            }
            // The engine shows its own error page. The failed navigation
            // usually says why first; if not, end the job shortly.
            "errorpage" => {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    api::send(api::Call::Page(id, r#"{"t":"navcheck"}"#.into()));
                });
            }
            "navcheck" => {
                let dead = with_api_page(id, |page| page.loading && !page.alive);
                if let Some(true) = dead {
                    let status = with_api_page(id, |page| page.status).flatten();
                    let mut answer = api::error(
                        "navigation",
                        format!(
                            "could not load the page{}",
                            status.map_or(String::new(), |s| format!(" (HTTP {s})"))
                        ),
                    );
                    answer["status"] = serde_json::json!(status);
                    return self.end_api_page(id, answer);
                }
            }
            "botcheck" => {
                let show = with_api_page(id, |page| {
                    let wanted = page.loading
                        && !page.shown
                        && page.job.as_ref().is_some_and(|j| j.request.show_bot_check);
                    if wanted {
                        page.shown = true;
                    }
                    wanted
                });
                if show == Some(true) {
                    return self.show_api_page(id);
                }
            }
            "ready" => {
                let start = with_api_page(id, |page| {
                    let start = page.loading && page.job.is_some();
                    page.loading = false;
                    (start, std::mem::take(&mut page.shown))
                });
                if let Some((start, shown)) = start {
                    if start {
                        run_api_script(id, None);
                    }
                    if shown {
                        return self.hide_api_page(Some(id));
                    }
                }
            }
            "unparsed" => run_api_script(id, run),
            "nodriver" => {
                let current = with_api_page(id, |page| Some(page.attempt) == run);
                if current == Some(true) {
                    return self.end_api_page(
                        id,
                        api::error(
                            "navigation",
                            "the page can't run scripts (it navigated to an error page?)",
                        ),
                    );
                }
            }
            "done" => {
                // Answers from the page's own load (run 0) count while it
                // loads; a script's answer counts if it is the latest run.
                let current = with_api_page(id, |page| {
                    page.job.is_some()
                        && match run {
                            Some(0) | None => page.loading,
                            Some(run) => !page.loading && run == page.attempt,
                        }
                });
                if current == Some(true) {
                    let mut answer = message;
                    if let Some(map) = answer.as_object_mut() {
                        map.remove("t");
                        map.remove("run");
                    }
                    return self.end_api_page(id, answer);
                }
            }
            _ => {}
        }
        Task::none()
    }

    /// Sends the answer for page `id`'s job. The page stays if it is kept
    /// and the answer allows it; otherwise it is destroyed.
    fn end_api_page(&mut self, id: u64, mut answer: serde_json::Value) -> Task<Message> {
        let ended = API_PAGES.with_borrow_mut(|pages| {
            let page = pages.get_mut(&id)?;
            let job = page.job.take()?;
            if answer.get("status").is_none_or(|s| s.is_null())
                && let Some(status) = page.status
            {
                answer["status"] = serde_json::json!(status);
            }
            let stays = page.keep && api::keeps_page(&answer);
            let shown = std::mem::take(&mut page.shown);
            if stays {
                page.loading = false;
            } else {
                pages.remove(&id);
            }
            Some((job, shown))
        });
        let Some((job, shown)) = ended else {
            return Task::none();
        };
        job.answer(answer);
        if shown {
            return self.hide_api_page(Some(id));
        }
        Task::none()
    }

    /// Shows API page `id` over the window so someone can pass its bot
    /// check. A headless RBz's window appears for as long as that takes.
    fn show_api_page(&mut self, id: u64) -> Task<Message> {
        let Some(window) = self.window else {
            return Task::none();
        };
        // Mapping the hidden window crashes winit under X11 (seen with
        // Xvfb), so a headless RBz only shows bot checks on Windows.
        if self.headless && !cfg!(windows) {
            eprintln!("rbz: can't show a bot check from a headless RBz on this system");
            with_api_page(id, |page| page.shown = false);
            return Task::none();
        }
        self.api_shown += 1;
        let bounds = Bounds {
            x: 0.0,
            y: 0.0,
            width: f64::from(self.size.width),
            height: f64::from(self.size.height),
        };
        with_api_page(id, |page| {
            page.page.set_bounds(bounds);
            page.page.bring_to_front();
        });
        eprintln!("rbz: showing an API page for its bot check");
        let show = if self.headless {
            window::set_mode(window, window::Mode::Windowed)
        } else {
            Task::none()
        };
        Task::batch([show, window::gain_focus(window)])
    }

    /// Moves a page shown for a bot check back out of sight (`id` is `None`
    /// when the page is already gone), hiding a headless RBz's window again
    /// once no page needs it.
    fn hide_api_page(&mut self, id: Option<u64>) -> Task<Message> {
        if let Some(id) = id {
            with_api_page(id, |page| page.page.set_bounds(API_PAGE_BOUNDS));
        }
        self.api_shown = self.api_shown.saturating_sub(1);
        match self.window {
            Some(window) if self.headless && self.api_shown == 0 => {
                window::set_mode(window, window::Mode::Hidden)
            }
            _ => Task::none(),
        }
    }

    /// Opens an out-of-sight page for an API job.
    fn open_api_page(&self, job: std::sync::Arc<api::Job>) -> Task<Message> {
        let Some(window) = self.window else {
            return Task::none();
        };
        let Some(url) = job.request.url.clone() else {
            job.answer(api::error("internal", "no address to open"));
            return Task::none();
        };
        let id = job.page;
        window::run(window, move |window| {
            let page = HeadlessPage::new(
                &Parent(window),
                &url,
                API_PAGE_BOUNDS,
                true,
                &job.request.driver_script(job.timeout_ms),
                job.request.rules,
                move |text| api::send(api::Call::Page(id, text)),
            )?;
            API_PAGES.with_borrow_mut(|pages| {
                pages.insert(
                    id,
                    ApiPage {
                        page,
                        keep: job.keep(),
                        job: Some(job),
                        loading: true,
                        attempt: 0,
                        as_body: false,
                        status: None,
                        alive: false,
                        shown: false,
                    },
                )
            });
            Ok(())
        })
        .map(move |result| Message::ApiPageCreated(id, result))
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        if std::env::var_os("RBZ_DEBUG").is_some()
            && !matches!(
                message,
                Message::Favicon(..) | Message::PumpPlatform | Message::ToolbarFrame
            )
        {
            eprintln!("rbz: {} message {message:?}", debug_ms());
        }
        let task = self.handle(message);
        self.sync_toolbar();
        let icons = self.request_favicons();
        Task::batch([task, icons])
    }

    /// Starts fetching icons for sites that tabs show and that have none yet.
    fn request_favicons(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        for tab in &self.tabs {
            let site = site(&tab.url);
            if site.is_empty() || !self.favicon_requested.insert(site.to_string()) {
                continue;
            }
            let site = site.to_string();
            tasks.push(Task::perform(
                {
                    let site = site.clone();
                    // Fetching runs curl, so keep it off the UI thread.
                    let (tx, rx) = iced::futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        let _ = tx.send(favicon::get(&site));
                    });
                    async move { rx.await.ok().flatten() }
                },
                move |bytes| Message::Favicon(site.clone(), bytes),
            ));
        }
        Task::batch(tasks)
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowReady(None) => {
                self.error = Some("no window to attach the webview to".into());
            }
            Message::WindowReady(Some(id)) => {
                self.window = Some(id);
                if let Some(port) = self.api_port
                    && api::enabled()
                {
                    api::announce_ready(port);
                }
                let waiting = std::mem::take(&mut self.api_waiting);
                let jobs = Task::batch(waiting.into_iter().map(|job| self.open_api_page(job)));
                if self.headless {
                    return jobs;
                }
                let page = self.activate(self.active);
                // The toolbar is made after the first page, so it is above it.
                return Task::batch([page.chain(self.create_toolbar()), jobs]);
            }
            Message::ToolbarCreated(Ok(())) => self.place_toolbar(),
            Message::ToolbarCreated(Err(err)) => {
                eprintln!("rbz: toolbar failed: {err}");
            }
            Message::ToolbarFrame => {}
            Message::Engine(TOOLBAR_ID, event) => {
                return match event {
                    EngineEvent::Ui(command) => self.toolbar_command(&command),
                    EngineEvent::Shortcut(name) => match named_shortcut(&name) {
                        Some(message) => self.handle(message),
                        None => Task::none(),
                    },
                    _ => Task::none(),
                };
            }
            Message::WebviewCreated(id, result) => match result {
                Ok(()) => {
                    if let Some(url) = self.tabs.iter().find(|t| t.id == id).map(|t| t.url.clone())
                    {
                        self.apply_zoom(id, &url);
                    }
                    if !self.tabs.iter().any(|t| t.id == id) {
                        // Closed while its webview was being created.
                        ENGINES.with_borrow_mut(|engines| engines.remove(&id));
                    } else if id != self.active {
                        with_engine(id, |e| e.set_visible(false));
                    } else {
                        // Re-apply bounds: some platforms ignore the initial ones
                        // for the second and later child webviews.
                        let bounds = self.page_bounds();
                        with_engine(id, |e| e.set_bounds(bounds));
                    }
                    // New webviews go on top; keep the toolbar above them.
                    with_toolbar(|t| t.bring_to_front());
                    self.unload_old_tabs();
                    self.error = None;
                }
                Err(err) => {
                    eprintln!("rbz: webview failed: {err}");
                    self.error = Some(err);
                }
            },
            Message::Resized(id, size) => {
                if Some(id) == self.window {
                    self.size = size;
                    let bounds = self.page_bounds();
                    with_engine(self.active, |e| e.set_bounds(bounds));
                    self.place_toolbar();
                }
            }
            Message::AddressChanged(value) => {
                let editing = self.editing.get_or_insert_with(omnibox::Omnibox::default);
                if let Some((start, end)) = editing.input(value, &self.history) {
                    return iced::widget::operation::select_range(ADDRESS_ID, start, end);
                }
            }
            Message::Go => {
                let url = match self.editing.take() {
                    Some(editing) => editing.target(),
                    None => normalize_input(&self.address),
                };
                return self.navigate(url);
            }
            Message::CommandChanged(value) => {
                if let Some(command) = &mut self.command
                    && let Some((start, end)) = command.input(value, &self.history)
                {
                    return iced::widget::operation::select_range(COMMAND_ID, start, end);
                }
            }
            Message::CommandSubmit => {
                if let Some(command) = &self.command {
                    let url = command.target();
                    self.command = None;
                    self.snapshot = None;
                    return self.open_tab(url);
                }
            }
            Message::CloseCommand => {
                if self.command.take().is_some() {
                    self.uncover_page();
                }
            }
            Message::MoveSelection(step) => {
                if let Some(command) = &mut self.command {
                    command.move_selection(step);
                } else if let Some(editing) = &mut self.editing {
                    editing.move_selection(step);
                }
            }
            Message::OpenSuggestion { url, new_tab } => {
                if new_tab {
                    self.command = None;
                    self.snapshot = None;
                    return self.open_tab(url);
                }
                self.editing = None;
                return self.navigate(url);
            }
            Message::Noop => {}
            Message::Back => with_engine(self.active, |e| e.back()),
            Message::Forward => with_engine(self.active, |e| e.forward()),
            Message::Reload => with_engine(self.active, |e| e.reload()),
            Message::Stop => {
                with_engine(self.active, |e| e.stop());
                let active = self.active;
                if let Some(tab) = self.tab_mut(active) {
                    tab.loading = false;
                }
            }
            Message::OpenedAgain(urls) => return self.opened_again(urls),
            Message::NewTab => {
                // Zen-style: a search bar in the middle of the window. The
                // page is hidden meanwhile, because the native webview would
                // otherwise cover the bar.
                self.menu = None;
                self.editing = None;
                if self.command.is_some() {
                    return iced::widget::operation::focus(COMMAND_ID);
                }
                self.close_overlay();
                self.command = Some(omnibox::Omnibox::new(&self.history));
                self.cover_page();
                return iced::widget::operation::focus(COMMAND_ID);
            }
            Message::SelectTab(id) => {
                self.menu = None;
                if id != self.active {
                    self.close_find();
                }
                self.editing = None;
                return self.activate(id);
            }
            Message::TabButton(id) => {
                let pinned = self.tabs.iter().any(|t| t.id == id && t.pinned);
                return if pinned {
                    self.unload_tab(id)
                } else {
                    self.close_tab(id)
                };
            }
            Message::UnloadTab(id) => {
                self.menu = None;
                return self.unload_tab(id);
            }
            Message::TogglePin(id) => {
                self.menu = None;
                if let Some(tab) = self.tab_mut(id) {
                    tab.pinned = !tab.pinned;
                }
                // Keep pinned tabs together at the top, in pin order.
                self.tabs.sort_by_key(|t| !t.pinned);
                self.save_session();
            }
            Message::ReloadTab(id) => {
                self.menu = None;
                if Self::is_loaded(id) {
                    with_engine(id, |e| e.reload());
                } else {
                    return self.activate(id);
                }
            }
            Message::OpenMenu(id) => {
                self.menu = if self.menu == Some(id) {
                    None
                } else {
                    Some(id)
                };
            }
            Message::CloseMenu => {
                if self.command.is_some() {
                    return self.update(Message::CloseCommand);
                }
                if self.overlay.is_some() {
                    self.close_overlay();
                    return Task::none();
                }
                if self.find.is_some() {
                    self.close_find();
                    return Task::none();
                }
                self.menu = None;
                self.show_history = false;
                self.show_settings = false;
                self.editing = None;
            }
            Message::ToggleHistory => {
                self.close_overlay();
                if self.hide_sidebar {
                    self.hide_sidebar = false;
                    self.relayout();
                }
                self.menu = None;
                self.show_settings = false;
                self.show_history = !self.show_history;
                self.history_query.clear();
            }
            Message::HistoryQuery(query) => self.history_query = query,
            Message::OpenFromHistory(url) => {
                self.show_history = false;
                self.editing = None;
                return self.navigate(url);
            }
            Message::ClearHistory => self.history.clear(),
            Message::CloseTab(id) => {
                self.menu = None;
                return self.close_tab(id);
            }
            Message::CloseActiveTab => return self.close_tab(self.active),
            Message::FocusAddress => {
                with_engine(self.active, |e| e.focus_parent());
                self.start_editing();
                return Task::batch([
                    iced::widget::operation::focus(ADDRESS_ID),
                    iced::widget::operation::select_all(ADDRESS_ID),
                ]);
            }
            // A click on the chrome must pull keyboard focus back from the
            // page; otherwise typing keeps going to the webview (Windows).
            Message::ChromeClicked => {
                with_engine(self.active, |e| e.focus_parent());
                if self.command.is_none() {
                    return iced::widget::operation::is_focused(ADDRESS_ID)
                        .map(Message::AddressFocused);
                }
            }
            Message::AddressFocused(true) => {
                // Like other browsers: the first click selects the whole
                // address, so typing replaces it and autofill can kick in.
                if self.editing.is_none() {
                    self.start_editing();
                    return iced::widget::operation::select_all(ADDRESS_ID);
                }
            }
            Message::AddressFocused(false) => self.editing = None,
            Message::Favicon(site, bytes) => {
                if let Some(bytes) = bytes {
                    self.favicons
                        .insert(site, iced::widget::image::Handle::from_bytes(bytes));
                }
            }
            Message::HoverPin(id) => self.hovered_pin = id,
            Message::ClearTabs => return self.clear_tabs(),
            Message::Zoom(step) => {
                let url = self.active_tab().map(|t| t.url.clone()).unwrap_or_default();
                let site = site(&url).to_string();
                let level = self.zoom.apply(&site, step);
                // Like other browsers, zoom applies to every tab on the site.
                for tab in &self.tabs {
                    if tab.id == self.active || (!site.is_empty() && self::site(&tab.url) == site) {
                        with_engine(tab.id, |e| e.set_zoom(level));
                    }
                }
            }
            Message::ToggleSettings => {
                self.close_overlay();
                if self.hide_sidebar {
                    self.hide_sidebar = false;
                    self.relayout();
                }
                self.menu = None;
                self.show_history = false;
                self.show_settings = !self.show_settings;
                self.import = None;
            }
            Message::Import(msg) => return self.import_update(msg),
            Message::SetSearch(engine) => {
                self.settings.search = engine;
                self.save_settings();
            }
            Message::HomeChanged(home) => {
                self.settings.home = home;
                self.save_settings();
            }
            Message::SetBlockAds(on) => {
                self.settings.block_ads = on;
                self.save_settings();
            }
            Message::SetPauseVideo(on) => {
                self.settings.pause_background_video = on;
                self.save_settings();
            }
            Message::ResetAllZoom => {
                self.zoom.reset_all();
                for tab in &self.tabs {
                    with_engine(tab.id, |e| e.set_zoom(1.0));
                }
            }
            Message::CopyLink => {
                let url = self.active_tab().map(|t| t.url.clone()).unwrap_or_default();
                self.copied = true;
                let (tx, rx) = iced::futures::channel::oneshot::channel::<()>();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    let _ = tx.send(());
                });
                return Task::batch([
                    iced::clipboard::write(url),
                    Task::perform(rx, |_| Message::CopiedDone),
                ]);
            }
            Message::CopiedDone => self.copied = false,
            Message::WindowDrag => {
                if let Some(id) = self.window {
                    return window::drag(id);
                }
            }
            Message::WindowMinimize => {
                if let Some(id) = self.window {
                    return window::minimize(id, true);
                }
            }
            Message::WindowMaximize => {
                if let Some(id) = self.window {
                    return window::toggle_maximize(id);
                }
            }
            Message::WindowClose => {
                self.close_overlay();
                if let Some(id) = self.window {
                    return window::close(id);
                }
            }
            Message::ToolbarHover(hover) => {
                if hover && !self.toolbar_hover {
                    self.hover_since = Some(Instant::now());
                }
                self.toolbar_hover = hover;
            }
            Message::ToggleSidebar => {
                self.close_overlay();
                self.hide_sidebar = !self.hide_sidebar;
                self.relayout();
            }
            Message::OpenOverlay(overlay) => {
                if self.overlay == Some(overlay) {
                    self.close_overlay();
                } else {
                    self.menu = None;
                    let was_covered = self.page_covered();
                    self.overlay = Some(overlay);
                    self.relayout();
                    if self.page_covered() && !was_covered {
                        self.cover_page();
                    } else if !self.page_covered() && was_covered {
                        self.uncover_page();
                    }
                }
            }
            Message::CloseOverlay => self.close_overlay(),
            Message::ToggleBookmark => {
                self.close_overlay();
                if let Some(tab) = self.active_tab() {
                    let (url, title) = (tab.url.clone(), tab.title.clone());
                    self.bookmarks.toggle(&url, &title);
                }
            }
            Message::OpenBookmark(url) => {
                self.close_overlay();
                self.editing = None;
                return self.navigate(url);
            }
            Message::RemoveBookmark(url) => self.bookmarks.remove(&url),
            Message::SetCompactToolbar(on) => {
                self.settings.compact_toolbar = on;
                self.save_settings();
                self.relayout();
            }
            Message::WindowResize(direction) => {
                if let Some(id) = self.window {
                    return window::drag_resize(id, direction);
                }
            }
            Message::OpenFind => {
                self.close_overlay();
                with_engine(self.active, |e| e.focus_parent());
                self.find.get_or_insert_with(FindBar::default);
                return Task::batch([
                    iced::widget::operation::focus(FIND_ID),
                    iced::widget::operation::select_all(FIND_ID),
                ]);
            }
            Message::FindChanged(query) => {
                if let Some(find) = &mut self.find {
                    with_engine(self.active, |e| e.find(&query, false, true));
                    find.query = query;
                    find.index = 1;
                }
            }
            Message::FindNext(backwards) => {
                if let Some(find) = &mut self.find
                    && !find.query.is_empty()
                {
                    with_engine(self.active, |e| e.find(&find.query, backwards, false));
                    if find.count > 0 {
                        find.index = if backwards {
                            (find.index as i64 - 2).rem_euclid(find.count as i64) as u32 + 1
                        } else {
                            find.index % find.count + 1
                        };
                    }
                }
            }
            Message::CloseFind => self.close_find(),
            Message::ReopenClosed => {
                self.close_overlay();
                if let Some(url) = self.closed.pop() {
                    return self.open_tab(url);
                }
            }
            Message::CycleTab(step) => {
                let count = self.tabs.len() as i32;
                if count > 1
                    && let Some(index) = self.tabs.iter().position(|t| t.id == self.active)
                {
                    let next = (index as i32 + step).rem_euclid(count) as usize;
                    let id = self.tabs[next].id;
                    return self.handle(Message::SelectTab(id));
                }
            }
            Message::SelectIndex(n) => {
                let tab = if n >= 9 {
                    self.tabs.last()
                } else {
                    self.tabs.get(n.saturating_sub(1))
                };
                if let Some(id) = tab.map(|t| t.id) {
                    return self.handle(Message::SelectTab(id));
                }
            }
            Message::Engine(id, event) => return self.apply(id, event),
            Message::Api(call) => return self.api_call(call),
            Message::ApiPageCreated(id, Err(err)) => {
                eprintln!("rbz: API page {id} failed: {err}");
                if let Some(job) = self.api_waiting_for_page(id) {
                    job.answer(api::error(
                        "internal",
                        format!("could not open a page: {err}"),
                    ));
                }
            }
            Message::ApiPageCreated(..) => {}
            Message::SetApi(on) => {
                self.settings.api = on;
                self.save_settings();
                match api::set_enabled(on, false) {
                    Ok(port) if on => {
                        self.api_port = Some(port);
                        if self.window.is_some() {
                            api::announce_ready(port);
                        }
                    }
                    Ok(_) => {}
                    Err(err) => eprintln!("rbz: API {err}"),
                }
            }
            Message::CopyApiToken => return iced::clipboard::write(api::token()),
            Message::PumpPlatform => rbz_engine::pump_platform(),
        }
        Task::none()
    }

    /// Starts editing the address bar, showing frequent pages to pick from.
    fn start_editing(&mut self) {
        let mut editing = omnibox::Omnibox::new(&self.history);
        editing.value = self.address.clone();
        self.editing = Some(editing);
    }

    /// Loads `url` in the active tab.
    fn navigate(&mut self, url: String) -> Task<Message> {
        self.address = url.clone();
        if let Some(tab) = self.tab_mut(self.active) {
            tab.url = url.clone();
        }
        if !Self::is_loaded(self.active) {
            return self.activate(self.active);
        }
        with_engine(self.active, |e| {
            e.navigate(&url);
            e.focus();
        });
        Task::none()
    }

    fn apply(&mut self, id: TabId, event: EngineEvent) -> Task<Message> {
        if let EngineEvent::LoadStarted(url)
        | EngineEvent::LoadFinished(url)
        | EngineEvent::UrlChanged(url) = &event
        {
            self.apply_zoom(id, url);
        }
        let active = id == self.active;
        let loading = matches!(event, EngineEvent::LoadStarted(_));
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        // Record history before the tab is updated (it borrows `self`).
        let (visit, title_for) = match &event {
            EngineEvent::LoadFinished(url) => (Some((url.clone(), tab.title.clone())), None),
            EngineEvent::TitleChanged(title) => (None, Some((tab.url.clone(), title.clone()))),
            _ => (None, None),
        };
        match event {
            EngineEvent::LoadStarted(url) | EngineEvent::LoadFinished(url) => {
                if loading && url != tab.url {
                    // A new page: drop the old title so history and the tab
                    // never pair the new URL with the previous page's title.
                    tab.title.clear();
                }
                tab.loading = loading;
                tab.url = url.clone();
                // A blank new tab keeps an empty address bar to type into.
                if active && url != "about:blank" {
                    self.address = url;
                }
                if !loading {
                    self.save_session();
                }
            }
            EngineEvent::TitleChanged(title) => {
                tab.title = title;
                self.save_session();
            }
            EngineEvent::NewWindowRequested(url) => return self.open_tab(url),
            EngineEvent::UrlChanged(url) => {
                tab.url = url.clone();
                if active && self.editing.is_none() {
                    self.address = url.clone();
                }
                self.save_session();
                let title = self
                    .tab_mut(id)
                    .map(|t| t.title.clone())
                    .unwrap_or_default();
                self.history.record_visit(&url, &title);
                return Task::none();
            }
            EngineEvent::FindResult(count) => {
                if active && let Some(find) = &mut self.find {
                    find.count = count;
                    if count == 0 {
                        find.index = 0;
                    } else if find.index == 0 || find.index > count {
                        find.index = 1;
                    }
                }
                return Task::none();
            }
            EngineEvent::Snapshot(png) => {
                if active && self.page_covered() {
                    if !png.is_empty() {
                        self.snapshot = Some(iced::widget::image::Handle::from_bytes(png));
                    }
                    with_engine(id, |e| e.set_visible(false));
                }
                return Task::none();
            }
            EngineEvent::Shortcut(name) => {
                return match named_shortcut(&name) {
                    Some(message) => self.handle(message),
                    None => Task::none(),
                };
            }
            EngineEvent::Ui(_) => {}
        }
        if let Some((url, title)) = visit {
            self.history.record_visit(&url, &title);
        }
        if let Some((url, title)) = title_for {
            self.history.record_title(&url, &title);
        }
        Task::none()
    }

    fn view(&self) -> Element<'_, Message> {
        let level = self
            .active_tab()
            .map_or(1.0, |t| self.zoom.level(site(&t.url)));
        let zoomed = (level - 1.0).abs() > 0.001;
        let shown = self.editing.as_ref().map_or(&self.address, |e| &e.value);
        // Room on the right for the zoom level and the copy link button.
        let right_room = if zoomed { 104.0 } else { 62.0 };
        let address_input = text_input(
            &format!("Search {} or type a URL", self.settings.search.name()),
            shown,
        )
        .id(ADDRESS_ID)
        .on_input(Message::AddressChanged)
        .on_submit(Message::Go)
        .padding(iced::Padding {
            top: 7.0,
            right: right_room,
            bottom: 7.0,
            left: 10.0,
        })
        .size(13)
        .style(address_style);
        let mut extras = row![]
            .spacing(2)
            .align_y(iced::Alignment::Center)
            .padding([0, 4]);
        if zoomed {
            // Shows the zoom when it isn't 100%; click to reset.
            extras = extras.push(
                button(text(zoom::percent(level)).size(11))
                    .padding([3, 6])
                    .on_press(Message::Zoom(zoom::Step::Reset))
                    .style(|_, status| tab_style(true, status)),
            );
        }
        let current = self.active_tab().map(|t| t.url.as_str()).unwrap_or("");
        let marked = self.bookmarks.contains(current);
        extras = extras.push(
            button(
                iced::widget::svg(icons::star(marked))
                    .width(14)
                    .height(14)
                    .style(move |_, _| iced::widget::svg::Style {
                        color: Some(if marked { ACCENT } else { DIM_TEXT }),
                    }),
            )
            .padding(5)
            .on_press(Message::ToggleBookmark)
            .style(|_, status| flat_style(status)),
        );
        extras = extras.push(
            button(
                iced::widget::svg(if self.copied {
                    icons::check()
                } else {
                    icons::link()
                })
                .width(14)
                .height(14)
                .style(|_, _| iced::widget::svg::Style {
                    color: Some(DIM_TEXT),
                }),
            )
            .padding(5)
            .on_press(Message::CopyLink)
            .style(|_, status| flat_style(status)),
        );
        let address = stack![
            address_input,
            container(extras)
                .align_right(Length::Fill)
                .center_y(Length::Fill)
        ]
        .height(Length::Shrink);

        // Pinned tabs: a grid of site tiles, like Zen's essentials.
        let mut tabs = column![].spacing(2);
        let pinned: Vec<&Tab> = self.tabs.iter().filter(|t| t.pinned).collect();
        if !pinned.is_empty() {
            let mut grid = column![].spacing(6);
            for chunk in pinned.chunks(PIN_COLUMNS) {
                let mut line = row![].spacing(6);
                for tab in chunk {
                    line = line.push(self.pin_tile(tab));
                }
                for _ in chunk.len()..PIN_COLUMNS {
                    line = line.push(iced::widget::space::horizontal());
                }
                grid = grid.push(line);
            }
            tabs = tabs.push(container(grid).padding([4, 0]));
            if let Some(tab) = pinned.iter().find(|t| self.menu == Some(t.id)) {
                tabs = tabs.push(self.tab_menu(tab));
            }
        }

        // A divider with Clear (closes the unpinned tabs), then New Tab.
        let has_unpinned = self.tabs.iter().any(|t| !t.pinned);
        let divider = container(text(""))
            .height(1)
            .width(Length::Fill)
            .style(|_| container::background(FIELD_BG));
        let mut separator = row![divider].spacing(6).align_y(iced::Alignment::Center);
        if has_unpinned {
            separator = separator.push(
                button(text("Clear").size(11).color(DIM_TEXT))
                    .padding([2, 6])
                    .on_press(Message::ClearTabs)
                    .style(|_, status| flat_style(status)),
            );
        }
        tabs = tabs.push(container(separator).padding([4, 4]));
        tabs = tabs.push(
            button(
                row![
                    container(text("+").size(16).color(DIM_TEXT))
                        .width(16)
                        .center_x(16),
                    text("New Tab").size(13).color(DIM_TEXT)
                ]
                .spacing(10)
                .align_y(iced::Alignment::Center),
            )
            .width(Length::Fill)
            .padding([6, 10])
            .on_press(Message::NewTab)
            .style(|_, status| tab_style(false, status)),
        );
        for tab in self.tabs.iter().filter(|t| !t.pinned) {
            tabs = tabs.push(self.tab_row(tab));
            if self.menu == Some(tab.id) {
                tabs = tabs.push(self.tab_menu(tab));
            }
        }

        let list: Element<'_, Message> = if let Some(panel) = &self.import {
            self.import_view(panel)
        } else if self.show_settings {
            self.settings_view()
        } else if self.show_history {
            self.history_view()
        } else {
            scrollable(tabs).height(Length::Fill).into()
        };
        let mut top = column![address].spacing(4);
        if let Some(find) = &self.find {
            let input = text_input("Find in page", &find.query)
                .id(FIND_ID)
                .on_input(Message::FindChanged)
                .on_submit(Message::FindNext(false))
                .padding([6, 10])
                .size(13)
                .style(address_style);
            let status = if find.query.is_empty() {
                String::new()
            } else {
                format!("{}/{}", find.index, find.count)
            };
            let small = |label, message| {
                button(text(label).size(12).center())
                    .width(22)
                    .height(26)
                    .padding(0)
                    .on_press(message)
                    .style(|_, status| flat_style(status))
            };
            top = top.push(
                row![
                    input,
                    text(status).size(11).color(DIM_TEXT),
                    small("\u{2191}", Message::FindNext(true)),
                    small("\u{2193}", Message::FindNext(false)),
                    small("\u{2715}", Message::CloseFind),
                ]
                .spacing(2)
                .align_y(iced::Alignment::Center),
            );
        }
        if let Some(editing) = &self.editing
            && !editing.suggestions.is_empty()
        {
            top = top.push(suggestion_list(editing, false, 12));
        }
        let bottom = row![
            toggle_svg_button(icons::history(), Message::ToggleHistory, self.show_history),
            toggle_svg_button(
                icons::settings(),
                Message::ToggleSettings,
                self.show_settings
            ),
        ]
        .spacing(2);
        // Menu, sidebar toggle and navigation sit at the top of the
        // sidebar, Zen style; the empty space beside them moves the window.
        let loading = self.active_tab().is_some_and(|t| t.loading);
        let nav = row![
            toggle_svg_button(
                icons::dots(),
                Message::OpenOverlay(Overlay::AppMenu),
                self.overlay == Some(Overlay::AppMenu)
            ),
            toggle_svg_button(icons::sidebar(), Message::ToggleSidebar, false),
            mouse_area(container(text("")).width(Length::Fill).height(32))
                .on_press(Message::WindowDrag)
                .on_double_click(Message::WindowMaximize),
            toggle_svg_button(icons::back(), Message::Back, false),
            toggle_svg_button(icons::forward(), Message::Forward, false),
            if loading {
                toggle_svg_button(icons::close(), Message::Stop, false)
            } else {
                toggle_svg_button(icons::reload(), Message::Reload, false)
            },
        ]
        .spacing(2)
        .align_y(iced::Alignment::Center);
        let nav = container(nav)
            .height(TOOLBAR_HEIGHT - 4.0)
            .center_y(TOOLBAR_HEIGHT - 4.0);
        let mut sidebar = column![nav, top, list]
            .spacing(8)
            .padding(iced::Padding {
                top: 4.0,
                right: 8.0,
                bottom: PAGE_MARGIN,
                left: 4.0,
            })
            .width(SIDEBAR_WIDTH - 4.0);
        if let Some(err) = &self.error {
            sidebar = sidebar.push(text(format!("Engine error: {err}")).size(12));
        }
        sidebar = sidebar.push(bottom);

        // The webview is a native surface placed over the empty area on the right.
        let page: Element<'_, Message> = match (self.page_covered(), &self.snapshot) {
            (true, Some(snapshot)) => container(
                iced::widget::image(snapshot.clone())
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .content_fit(iced::ContentFit::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into(),
            _ => container(text(""))
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        };
        // Without a system frame, the margins around the page are the
        // window's resize handles.
        use window::Direction;
        let edge = |width: Length, height: Length, direction, interaction| {
            mouse_area(container(text("")).width(width).height(height))
                .on_press(Message::WindowResize(direction))
                .interaction(interaction)
        };
        let page = column![
            row![
                page,
                edge(
                    Length::Fixed(PAGE_MARGIN),
                    Length::Fill,
                    Direction::East,
                    mouse::Interaction::ResizingHorizontally
                ),
            ]
            .height(Length::Fill),
            row![
                edge(
                    Length::Fill,
                    Length::Fixed(PAGE_MARGIN),
                    Direction::South,
                    mouse::Interaction::ResizingVertically
                ),
                edge(
                    Length::Fixed(PAGE_MARGIN),
                    Length::Fixed(PAGE_MARGIN),
                    Direction::SouthEast,
                    mouse::Interaction::ResizingDiagonallyDown
                ),
            ],
        ];
        let west = edge(
            Length::Fixed(4.0),
            Length::Fill,
            Direction::West,
            mouse::Interaction::ResizingHorizontally,
        );
        let mut body = row![west];
        if !self.hide_sidebar {
            body = body.push(sidebar);
        }
        // The toolbar is a webview of its own drawn over the top of the page
        // column. In compact mode only a thin strip shows here, which drops
        // the toolbar down over the page when the mouse reaches it.
        let top: Element<'_, Message> = if self.settings.compact_toolbar {
            mouse_area(container(text("")).width(Length::Fill).height(PAGE_MARGIN))
                .on_enter(Message::ToolbarHover(true))
                .on_move(|_| Message::ToolbarHover(true))
                .into()
        } else {
            mouse_area(
                container(text(""))
                    .width(Length::Fill)
                    .height(TOOLBAR_HEIGHT),
            )
            .on_press(Message::WindowDrag)
            .into()
        };
        let body = body.push(column![top, page]).height(Length::Fill);
        let base = container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(|_| container::background(SIDEBAR_BG));

        if let Some(command) = &self.command {
            return stack![base, self.command_bar(command)].into();
        }
        match self.overlay {
            Some(overlay) => {
                let panel = match overlay {
                    Overlay::AppMenu => container(self.app_menu())
                        .padding(iced::Padding::ZERO.top(TOOLBAR_HEIGHT).left(6.0)),
                    Overlay::Bookmarks => container(self.bookmarks_list())
                        .align_right(Length::Fill)
                        .padding(iced::Padding::ZERO.top(TOOLBAR_HEIGHT).right(100.0)),
                };
                // Clicking anywhere outside the panel closes it.
                let backdrop =
                    mouse_area(container(text("")).width(Length::Fill).height(Length::Fill))
                        .on_press(Message::CloseOverlay);
                stack![base, backdrop, panel].into()
            }
            None => base.into(),
        }
    }

    /// The ⋯ menu.
    fn app_menu(&self) -> Element<'_, Message> {
        let item = |label: &'static str, shortcut: &'static str, message: Message| {
            button(
                row![
                    text(label).size(13).width(Length::Fill),
                    text(shortcut).size(11).color(DIM_TEXT)
                ]
                .align_y(iced::Alignment::Center),
            )
            .width(Length::Fill)
            .padding([7, 12])
            .on_press(message)
            .style(|_, status| tab_style(false, status))
        };
        let url = self.active_tab().map(|t| t.url.as_str()).unwrap_or("");
        let marked = self.bookmarks.contains(url);
        let level = self.zoom.level(site(url));
        let zoom_button = |label: &'static str, message: Message| {
            button(text(label).size(14).center())
                .width(30)
                .height(28)
                .padding(0)
                .on_press(message)
                .style(|_, status| pin_style(false, status))
        };
        let zoom_row = row![
            text("Zoom").size(13).width(Length::Fill),
            zoom_button("\u{2212}", Message::Zoom(zoom::Step::Out)),
            button(text(zoom::percent(level)).size(12).center())
                .width(52)
                .padding([6, 0])
                .on_press(Message::Zoom(zoom::Step::Reset))
                .style(|_, status| tab_style(false, status)),
            zoom_button("+", Message::Zoom(zoom::Step::In)),
        ]
        .spacing(4)
        .padding([2, 12])
        .align_y(iced::Alignment::Center);
        let divider = || {
            container(text(""))
                .height(1)
                .width(Length::Fill)
                .style(|_| container::background(FIELD_BG))
        };
        let items = column![
            item("New tab", "Ctrl+T", Message::NewTab),
            item("Reopen closed tab", "Ctrl+Shift+T", Message::ReopenClosed),
            divider(),
            item(
                if marked {
                    "Remove bookmark"
                } else {
                    "Bookmark this page"
                },
                "",
                Message::ToggleBookmark
            ),
            item("Bookmarks", "", Message::OpenOverlay(Overlay::Bookmarks)),
            item("History", "Ctrl+H", Message::ToggleHistory),
            divider(),
            item("Find in page", "Ctrl+F", Message::OpenFind),
            zoom_row,
            divider(),
            item("Settings", "", Message::ToggleSettings),
            item("Exit", "", Message::WindowClose),
        ]
        .spacing(2);
        popup(items, 250.0)
    }

    /// Every bookmark, to open or remove.
    fn bookmarks_list(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(1);
        if self.bookmarks.items().is_empty() {
            list = list.push(
                container(
                    text("No bookmarks yet. Click the star in the address bar to add one.")
                        .size(12)
                        .color(DIM_TEXT),
                )
                .padding([8, 10]),
            );
        }
        for mark in self.bookmarks.items() {
            list = list.push(
                row![
                    button(
                        row![
                            self.favicon(&mark.url, 16.0, true),
                            text(mark.label())
                                .size(13)
                                .wrapping(Wrapping::None)
                                .width(Length::Fill)
                        ]
                        .spacing(8)
                        .align_y(iced::Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .on_press(Message::OpenBookmark(mark.url.clone()))
                    .style(|_, status| tab_style(false, status)),
                    button(text("\u{2715}").size(11).center())
                        .width(24)
                        .height(24)
                        .padding(0)
                        .on_press(Message::RemoveBookmark(mark.url.clone()))
                        .style(|_, status| flat_style(status)),
                ]
                .spacing(2)
                .align_y(iced::Alignment::Center),
            );
        }
        popup(scrollable(list).height(Length::Shrink), 300.0)
    }

    /// The centered search bar shown by Ctrl+T and the New tab button.
    fn command_bar<'a>(&self, command: &'a omnibox::Omnibox) -> Element<'a, Message> {
        let input = text_input("Search Google or type a URL", &command.value)
            .id(COMMAND_ID)
            .on_input(Message::CommandChanged)
            .on_submit(Message::CommandSubmit)
            .padding([12, 16])
            .size(17)
            .style(address_style);
        let mut card = column![input].spacing(6);
        if !command.suggestions.is_empty() {
            card = card.push(suggestion_list(command, true, 14));
        }
        let card = mouse_area(
            container(card)
                .padding(10)
                .width(640)
                .style(|_| container::Style {
                    background: Some(Background::Color(MENU_BG)),
                    border: Border {
                        radius: 14.0.into(),
                        width: 1.0,
                        color: FIELD_BG,
                    },
                    ..container::Style::default()
                }),
        )
        .on_press(Message::Noop);

        // Like Zen: the search field sits just above the middle of the
        // window, with suggestions opening downwards.
        let top = (self.size.height * 0.5 - 150.0).max(40.0);
        mouse_area(
            container(card)
                .center_x(Length::Fill)
                .height(Length::Fill)
                .padding(iced::Padding::ZERO.top(top))
                .style(|_| container::background(BACKDROP)),
        )
        .on_press(Message::CloseCommand)
        .into()
    }

    fn tab_row<'a>(&self, tab: &'a Tab) -> Element<'a, Message> {
        let active = tab.id == self.active;
        let loaded = Self::is_loaded(tab.id);
        let label = text(tab.label())
            .size(13)
            .wrapping(Wrapping::None)
            .width(Length::Fill)
            .color(if loaded || active { TEXT } else { DIM_TEXT });

        let mut content = row![
            self.favicon(&tab.url, 16.0, loaded || active),
            container(label).clip(true).width(Length::Fill)
        ]
        .spacing(10)
        .align_y(iced::Alignment::Center);
        // Pinned tabs show − to unload them (they always stay in the list);
        // other tabs show ✕, which closes them.
        let symbol = match (tab.pinned, loaded) {
            (true, true) => Some("\u{2212}"),
            (true, false) => None,
            (false, _) => Some("\u{2715}"),
        };
        if let Some(symbol) = symbol {
            content = content.push(
                button(text(symbol).size(12).center())
                    .width(22)
                    .height(22)
                    .padding(0)
                    .on_press(Message::TabButton(tab.id))
                    .style(|_, status| flat_style(status)),
            );
        }

        let row = button(content)
            .width(Length::Fill)
            .padding([5, 10])
            .on_press(Message::SelectTab(tab.id))
            .style(move |_, status| tab_style(active, status));
        mouse_area(row)
            .on_right_press(Message::OpenMenu(tab.id))
            .into()
    }

    /// A pinned tab as a square tile with its site icon. A loaded tile shows
    /// − on hover, which unloads it; unloaded tiles are dimmed.
    fn pin_tile<'a>(&self, tab: &'a Tab) -> Element<'a, Message> {
        let active = tab.id == self.active;
        let loaded = Self::is_loaded(tab.id);
        let tile = button(
            container(self.favicon(&tab.url, 22.0, loaded || active))
                .center_x(Length::Fill)
                .center_y(Length::Fill),
        )
        .width(Length::Fill)
        .height(PIN_TILE_HEIGHT)
        .padding(0)
        .on_press(Message::SelectTab(tab.id))
        .style(move |_, status| pin_style(active, status));
        let mut layers = stack![tile].width(Length::Fill);
        if loaded && self.hovered_pin == Some(tab.id) {
            layers = layers.push(
                container(
                    button(text("\u{2212}").size(11).center())
                        .width(18)
                        .height(18)
                        .padding(0)
                        .on_press(Message::TabButton(tab.id))
                        .style(|_, status| flat_style(status)),
                )
                .align_right(Length::Fill)
                .padding(3),
            );
        }
        mouse_area(layers)
            .on_enter(Message::HoverPin(Some(tab.id)))
            .on_exit(Message::HoverPin(None))
            .on_right_press(Message::OpenMenu(tab.id))
            .into()
    }

    /// The site icon for `url`, or its first letter until the icon arrives.
    fn favicon(&self, url: &str, size: f32, bright: bool) -> Element<'static, Message> {
        let site = site(url);
        let opacity: f32 = if bright { 1.0 } else { 0.45 };
        if let Some(handle) = self.favicons.get(site) {
            return iced::widget::image(handle.clone())
                .width(size)
                .height(size)
                .opacity(opacity)
                .into();
        }
        let letter = site
            .trim_start_matches("www.")
            .chars()
            .next()
            .map(|c| c.to_ascii_uppercase().to_string())
            .unwrap_or_default();
        let color = if bright { TEXT } else { DIM_TEXT };
        container(text(letter).size(size * 0.6).color(color))
            .width(size)
            .height(size)
            .center_x(size)
            .center_y(size)
            .style(|_| container::Style {
                background: Some(Background::Color(FIELD_BG)),
                border: Border::default().rounded(4),
                ..container::Style::default()
            })
            .into()
    }

    /// The settings panel, shown in the sidebar.
    fn settings_view(&self) -> Element<'_, Message> {
        let heading = |label| text(label).size(11).color(DIM_TEXT);
        let mut engines = row![].spacing(4);
        for engine in settings::SearchEngine::ALL {
            let active = self.settings.search == engine;
            engines = engines.push(
                button(text(engine.name()).size(11).center())
                    .width(Length::Fill)
                    .padding([6, 4])
                    .on_press(Message::SetSearch(engine))
                    .style(move |_, status| pin_style(active, status)),
            );
        }
        let home = text_input("https://www.google.com", &self.settings.home)
            .on_input(Message::HomeChanged)
            .padding([6, 10])
            .size(12)
            .style(address_style);
        let switch = |label, on: bool, message: fn(bool) -> Message| {
            iced::widget::toggler(on)
                .label(label)
                .text_size(13)
                .size(16)
                .spacing(8)
                .on_toggle(message)
        };
        let action = |label, message| {
            button(text(label).size(12))
                .width(Length::Fill)
                .padding([6, 10])
                .on_press(message)
                .style(|_, status| pin_style(false, status))
        };
        // Builds without the importer have no button for it.
        let import_button: Element<'_, Message> = if import::AVAILABLE {
            action(
                "Import from another browser",
                Message::Import(import::Msg::Open),
            )
            .into()
        } else {
            column![].into()
        };
        let content = column![
            text("Settings").size(15),
            heading("Search engine"),
            engines,
            heading("Home page"),
            home,
            heading("Browsing"),
            switch(
                "Block ads and trackers",
                self.settings.block_ads,
                Message::SetBlockAds
            ),
            switch(
                "Pause videos in background tabs (not YouTube)",
                self.settings.pause_background_video,
                Message::SetPauseVideo
            ),
            switch(
                "Hide the toolbar until the mouse reaches the top",
                self.settings.compact_toolbar,
                Message::SetCompactToolbar
            ),
            heading("For scripts"),
            switch(
                "Local API (127.0.0.1:9223)",
                self.settings.api,
                Message::SetApi
            ),
            action("Copy API token", Message::CopyApiToken),
            heading("Data"),
            import_button,
            action("Reset zoom on all sites", Message::ResetAllZoom),
            action("Clear history", Message::ClearHistory),
            text(format!("RBz {}", env!("CARGO_PKG_VERSION")))
                .size(11)
                .color(DIM_TEXT),
        ]
        .spacing(8)
        .padding([4, 6]);
        scrollable(content).height(Length::Fill).into()
    }

    /// The history panel: a search box and recent visits, newest first.
    fn history_view(&self) -> Element<'_, Message> {
        let query = self.history_query.to_lowercase();
        let search = text_input("Search history", &self.history_query)
            .on_input(Message::HistoryQuery)
            .padding([6, 10])
            .size(13)
            .style(address_style);

        let mut list = column![].spacing(1);
        let matches = self
            .history
            .entries()
            .filter(|e| {
                query.is_empty()
                    || e.url.to_lowercase().contains(&query)
                    || e.title.to_lowercase().contains(&query)
            })
            .take(300);
        let mut any = false;
        for entry in matches {
            any = true;
            let title = if entry.title.is_empty() {
                entry.url.as_str()
            } else {
                entry.title.as_str()
            };
            let detail = format!(
                "{}  \u{00B7}  {}",
                history::ago(entry.time),
                host(&entry.url)
            );
            let item = column![
                text(title).size(13).wrapping(Wrapping::None),
                text(detail)
                    .size(11)
                    .color(DIM_TEXT)
                    .wrapping(Wrapping::None),
            ]
            .spacing(1);
            list = list.push(
                button(container(item).clip(true).width(Length::Fill))
                    .width(Length::Fill)
                    .padding([5, 10])
                    .on_press(Message::OpenFromHistory(entry.url.clone()))
                    .style(|_, status| tab_style(false, status)),
            );
        }
        if !any {
            let empty = if self.history.is_empty() {
                "No history yet"
            } else {
                "No matches"
            };
            list = list.push(container(text(empty).size(13).color(DIM_TEXT)).padding([5, 10]));
        }

        let clear = button(text("Clear history").size(12))
            .padding([5, 10])
            .on_press(Message::ClearHistory)
            .style(|_, status| flat_style(status));

        column![search, scrollable(list).height(Length::Fill), clear]
            .spacing(6)
            .height(Length::Fill)
            .into()
    }

    /// The right-click menu, shown inline under its tab so it never ends up
    /// behind the page (the webview is drawn above the chrome).
    fn tab_menu<'a>(&self, tab: &'a Tab) -> Element<'a, Message> {
        let loaded = Self::is_loaded(tab.id);
        let item = |label: &'a str, message: Message| {
            button(text(label).size(13))
                .width(Length::Fill)
                .padding([5, 10])
                .on_press(message)
                .style(|_, status| tab_style(false, status))
        };
        let mut items = column![].spacing(1);
        items = items.push(item(
            if loaded { "Reload" } else { "Load" },
            Message::ReloadTab(tab.id),
        ));
        if loaded && tab.pinned {
            items = items.push(item("Unload", Message::UnloadTab(tab.id)));
        }
        items = items.push(item(
            if tab.pinned { "Unpin tab" } else { "Pin tab" },
            Message::TogglePin(tab.id),
        ));
        if !tab.pinned {
            items = items.push(item("Close tab", Message::CloseTab(tab.id)));
        }
        container(items)
            .padding(4)
            .width(Length::Fill)
            .style(|_| container::Style {
                background: Some(Background::Color(MENU_BG)),
                border: Border::default().rounded(8),
                ..container::Style::default()
            })
            .into()
    }

    fn subscription(&self) -> Subscription<Message> {
        // Only Linux needs a timer, to drive the GTK loop WebKitGTK runs on.
        // On Windows and macOS the app sleeps until the user or the page does
        // something, so an idle window uses no CPU.
        let pump = if rbz_engine::NEEDS_PUMP {
            iced::time::every(Duration::from_millis(16)).map(|_| Message::PumpPlatform)
        } else {
            Subscription::none()
        };
        // Frames only while the toolbar slides, or waits for the mouse.
        let frames = if self.slide.is_some() || self.hover_since.is_some() {
            iced::time::every(Duration::from_millis(8)).map(|_| Message::ToolbarFrame)
        } else {
            Subscription::none()
        };
        Subscription::batch([
            frames,
            window::resize_events().map(|(id, size)| Message::Resized(id, size)),
            Subscription::run(engine_events),
            Subscription::run(opened_again),
            Subscription::run(api_calls),
            iced::event::listen_with(|event, status, _window| {
                if std::env::var_os("RBZ_DEBUG").is_some()
                    && matches!(
                        event,
                        Event::Mouse(
                            mouse::Event::ButtonPressed(_)
                                | mouse::Event::ButtonReleased(_)
                                | mouse::Event::CursorEntered
                                | mouse::Event::CursorLeft
                        ) | Event::Window(window::Event::Focused | window::Event::Unfocused)
                    )
                {
                    eprintln!("rbz: {} event {event:?} {status:?}", debug_ms());
                }
                None
            }),
            iced::event::listen_with(|event, status, _window| {
                if std::env::var_os("RBZ_DEBUG").is_some()
                    && let Event::Mouse(mouse::Event::CursorMoved { position }) = event
                {
                    eprintln!("rbz: {} cursor {position:?} {status:?}", debug_ms());
                }
                None
            }),
            iced::event::listen_with(|event, _status, _window| match event {
                Event::Mouse(mouse::Event::ButtonPressed(_)) => Some(Message::ChromeClicked),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key::Named::Escape),
                    ..
                }) => Some(Message::CloseMenu),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key::Named::ArrowDown),
                    ..
                }) => Some(Message::MoveSelection(1)),
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(key::Named::ArrowUp),
                    ..
                }) => Some(Message::MoveSelection(-1)),
                Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => {
                    shortcut(&key, modifiers)
                }
                _ => None,
            }),
            pump,
        ])
    }
}

/// Dropdown rows for an address bar: past searches and pages, the picked
/// one highlighted.
fn suggestion_list(omnibox: &omnibox::Omnibox, new_tab: bool, size: u32) -> Element<'_, Message> {
    let size = size as f32;
    let mut list = column![].spacing(1);
    for (i, suggestion) in omnibox.suggestions.iter().enumerate() {
        let (main, detail) = match suggestion {
            history::Suggestion::Search(terms) => (terms.as_str(), "Google search".to_string()),
            history::Suggestion::Page { url, title } => {
                let bare = history::bare(url);
                if title.is_empty() {
                    (bare, String::new())
                } else {
                    (title.as_str(), bare.to_string())
                }
            }
        };
        let mut item = column![text(main).size(size).wrapping(Wrapping::None)].spacing(1);
        if !detail.is_empty() {
            item = item.push(
                text(detail)
                    .size(size - 2.0)
                    .color(DIM_TEXT)
                    .wrapping(Wrapping::None),
            );
        }
        let selected = omnibox.selected == Some(i);
        list = list.push(
            button(container(item).clip(true).width(Length::Fill))
                .width(Length::Fill)
                .padding([5, 10])
                .on_press(Message::OpenSuggestion {
                    url: omnibox::suggestion_url(suggestion),
                    new_tab,
                })
                .style(move |_, status| tab_style(selected, status)),
        );
    }
    list.into()
}

/// The host part of a URL, for compact display.
/// Wall-clock milliseconds, to line debug logs up with the test script.
fn debug_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

/// The host a tab's icon is looked up by (empty for non-web pages).
fn site(url: &str) -> &str {
    if url.starts_with("http://") || url.starts_with("https://") {
        let host = host(url);
        host.split(':').next().unwrap_or(host)
    } else {
        ""
    }
}

fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// Keyboard shortcuts, active while the browser chrome has focus. The page
/// forwards the same ones by name (see `named_shortcut`).
fn shortcut(key: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<Message> {
    if let keyboard::Key::Named(key::Named::F5) = key.as_ref() {
        return Some(Message::Reload);
    }
    if !modifiers.command() || modifiers.alt() {
        return None;
    }
    let name = match key.as_ref() {
        keyboard::Key::Named(key::Named::Tab) if modifiers.shift() => "prev-tab".to_string(),
        keyboard::Key::Named(key::Named::Tab) => "next-tab".to_string(),
        keyboard::Key::Character(c) => {
            let c = c.to_lowercase();
            match (modifiers.shift(), c.as_str()) {
                (true, "t") => "reopen".to_string(),
                (true, "+" | "=") | (false, "+" | "=") => "zoom-in".to_string(),
                (false, "-") => "zoom-out".to_string(),
                (false, "0") => "zoom-reset".to_string(),
                (false, "r") => return Some(Message::Reload),
                (false, "t" | "w" | "l" | "h" | "f") => c,
                (false, d) if d.len() == 1 && d.chars().all(|ch| ('1'..='9').contains(&ch)) => {
                    format!("tab-{d}")
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    named_shortcut(&name)
}

/// Browser shortcuts by name, shared by the chrome and the page.
fn named_shortcut(name: &str) -> Option<Message> {
    Some(match name {
        "t" => Message::NewTab,
        "w" => Message::CloseActiveTab,
        "l" => Message::FocusAddress,
        "h" => Message::ToggleHistory,
        "f" => Message::OpenFind,
        "reopen" => Message::ReopenClosed,
        "next-tab" => Message::CycleTab(1),
        "prev-tab" => Message::CycleTab(-1),
        "zoom-in" => Message::Zoom(zoom::Step::In),
        "zoom-out" => Message::Zoom(zoom::Step::Out),
        "zoom-reset" => Message::Zoom(zoom::Step::Reset),
        _ => Message::SelectIndex(name.strip_prefix("tab-")?.parse().ok()?),
    })
}

const SIDEBAR_BG: Color = Color::from_rgb(0.11, 0.11, 0.13);
const FIELD_BG: Color = Color::from_rgb(0.18, 0.18, 0.21);
const HOVER_BG: Color = Color::from_rgb(0.16, 0.16, 0.19);
const ACTIVE_BG: Color = Color::from_rgb(0.23, 0.23, 0.27);
const TEXT: Color = Color::from_rgb(0.88, 0.88, 0.92);
const DIM_TEXT: Color = Color::from_rgb(0.55, 0.55, 0.6);
const MENU_BG: Color = Color::from_rgb(0.15, 0.15, 0.18);
const BACKDROP: Color = Color::from_rgba(0.0, 0.0, 0.0, 0.5);
const ACCENT: Color = Color::from_rgb(0.55, 0.45, 0.95);

/// A floating panel for menus.
fn popup<'a>(content: impl Into<Element<'a, Message>>, width: f32) -> Element<'a, Message> {
    // Swallow clicks so they don't reach the backdrop, which closes it.
    mouse_area(
        container(content)
            .padding(6)
            .width(width)
            .style(|_| container::Style {
                background: Some(Background::Color(MENU_BG)),
                border: Border {
                    radius: 10.0.into(),
                    width: 1.0,
                    color: FIELD_BG,
                },
                shadow: iced::Shadow {
                    color: Color::from_rgba(0.0, 0.0, 0.0, 0.5),
                    offset: iced::Vector::new(0.0, 4.0),
                    blur_radius: 16.0,
                },
                ..container::Style::default()
            }),
    )
    .on_press(Message::Noop)
    .into()
}

fn toggle_svg_button(
    icon: iced::widget::svg::Handle,
    message: Message,
    active: bool,
) -> Element<'static, Message> {
    button(
        iced::widget::svg(icon)
            .width(16)
            .height(16)
            .style(|_, _| iced::widget::svg::Style { color: Some(TEXT) }),
    )
    .width(32)
    .height(32)
    .padding(8)
    .on_press(message)
    .style(move |_, status| tab_style(active, status))
    .into()
}

fn pin_style(active: bool, status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let background = if active {
        ACTIVE_BG
    } else if hover {
        HOVER_BG
    } else {
        FIELD_BG
    };
    button::Style {
        background: Some(Background::Color(background)),
        text_color: TEXT,
        border: Border {
            radius: 10.0.into(),
            width: if active { 1.0 } else { 0.0 },
            color: ACCENT,
        },
        ..button::Style::default()
    }
}

fn flat_style(status: button::Status) -> button::Style {
    let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: hover.then_some(Background::Color(FIELD_BG)),
        text_color: TEXT,
        border: Border::default().rounded(8),
        ..button::Style::default()
    }
}

fn tab_style(active: bool, status: button::Status) -> button::Style {
    let background = if active {
        Some(ACTIVE_BG)
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(HOVER_BG)
    } else {
        None
    };
    button::Style {
        background: background.map(Background::Color),
        text_color: TEXT,
        border: Border::default().rounded(8),
        ..button::Style::default()
    }
}

fn address_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let focused = matches!(status, text_input::Status::Focused { .. });
    text_input::Style {
        background: Background::Color(FIELD_BG),
        border: Border {
            radius: 8.0.into(),
            width: 1.0,
            color: if focused { ACCENT } else { FIELD_BG },
        },
        value: TEXT,
        placeholder: Color::from_rgb(0.5, 0.5, 0.55),
        ..text_input::default(theme, status)
    }
}

/// Runs (or re-runs) an API job's script once its page is ready. With
/// `unparsed`, the run with that number didn't parse: an expression that
/// failed is tried again as a function body, and a body that failed ends
/// the job with an error.
fn run_api_script(id: u64, unparsed: Option<u32>) {
    let failed = API_PAGES.with_borrow_mut(|pages| {
        let page = pages.get_mut(&id)?;
        let job = page.job.clone()?;
        if let Some(run) = unparsed {
            if run != page.attempt {
                return None; // an older run, already replaced
            }
            if page.as_body {
                page.job = None;
                let url = page.page.current_url();
                if !page.keep {
                    pages.remove(&id);
                }
                return Some((job, url));
            }
            page.as_body = true;
        }
        page.attempt += 1;
        match &job.request.script {
            Some(script) => {
                page.page
                    .run_script(&api::user_script(script, page.attempt, page.as_body))
            }
            None => page.page.run_script(&api::no_script(page.attempt)),
        }
        page.page.run_script(&api::probe_script(page.attempt));
        None
    });
    if let Some((job, url)) = failed {
        let mut answer = api::error("script", "the script has a syntax error");
        answer["url"] = serde_json::json!(url);
        job.answer(answer);
    }
}

/// Runs `f` on API page `id`, if it is open.
fn with_api_page<T>(id: u64, f: impl FnOnce(&mut ApiPage) -> T) -> Option<T> {
    API_PAGES.with_borrow_mut(|pages| pages.get_mut(&id).map(f))
}

/// Adapts iced's window reference to the sized handle type wry expects.
struct Parent<'a>(&'a dyn Window);

impl HasWindowHandle for Parent<'_> {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        self.0.window_handle()
    }
}
