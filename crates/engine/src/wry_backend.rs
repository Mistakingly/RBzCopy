use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use raw_window_handle::HasWindowHandle;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

use crate::{Bounds, Engine, EngineEvent};

/// Forwards browser shortcuts from the page to the shell, so Ctrl+T and the
/// rest work whether the page or the sidebar has keyboard focus.
const SHORTCUT_SCRIPT: &str = r#"
window.addEventListener('keydown', function (e) {
  if (e.altKey || !(e.ctrlKey || e.metaKey)) return;
  var key = (e.key || '').toLowerCase();
  var name = null;
  if (e.shiftKey) {
    if (key === 't') name = 'reopen';
    else if (key === 'tab') name = 'prev-tab';
    else if (key === '+') name = 'zoom-in';
  } else if (['t', 'w', 'l', 'h', 'f'].indexOf(key) !== -1) name = key;
  else if (key === '=' || key === '+') name = 'zoom-in';
  else if (key === '-') name = 'zoom-out';
  else if (key === '0') name = 'zoom-reset';
  else if (key === 'tab') name = 'next-tab';
  else if (/^[1-9]$/.test(key)) name = 'tab-' + key;
  if (!name) return;
  e.preventDefault();
  e.stopPropagation();
  window.ipc.postMessage('rbz-shortcut:' + name);
}, true);
var rbzLastWheel = 0;
window.addEventListener('wheel', function (e) {
  if (!e.ctrlKey || e.deltaY === 0) return;
  e.preventDefault();
  var now = Date.now();
  if (now - rbzLastWheel < 80) return;
  rbzLastWheel = now;
  window.ipc.postMessage('rbz-shortcut:' + (e.deltaY < 0 ? 'zoom-in' : 'zoom-out'));
}, { capture: true, passive: false });
(function () {
  if (window.top !== window) return;
  var last = location.href;
  function report() {
    if (location.href === last) return;
    last = location.href;
    window.ipc.postMessage('rbz-url:' + last);
  }
  ['pushState', 'replaceState'].forEach(function (name) {
    var original = history[name];
    history[name] = function () {
      var result = original.apply(this, arguments);
      setTimeout(report, 0);
      return result;
    };
  });
  window.addEventListener('popstate', report);
  window.addEventListener('hashchange', report);
})();
"#;

/// Selects the next match with the browser's own find, and reports how many
/// matches the page text has.
const FIND_SCRIPT: &str = r#"(function (q, back, restart) {
  var sel = window.getSelection();
  if (restart || !q) sel.removeAllRanges();
  var count = 0;
  if (q) {
    var found = window.find(q, false, back, true, false, false, false);
    var text = ((document.body && document.body.innerText) || '').toLowerCase();
    var needle = q.toLowerCase();
    for (var i = text.indexOf(needle); i !== -1; i = text.indexOf(needle, i + needle.length)) count++;
    if (!found) count = 0;
  }
  window.ipc.postMessage('rbz-find:' + count);
})"#;

/// A JavaScript string literal for `text`.
pub fn js_string(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Pauses every audio and video element on the page, except on YouTube,
/// which is often left playing music in the background.
const PAUSE_SCRIPT: &str = r#"
(function () {
  var host = location.hostname;
  if (host === 'youtube.com' || host.endsWith('.youtube.com')) return;
  document.querySelectorAll('video, audio').forEach(function (m) {
    try { m.pause(); } catch (e) {}
  });
})();
"#;

thread_local! {
    // One shared context for every tab: one profile on disk (cookies,
    // logins, cache, site data) and, on Windows, one set of WebView2
    // processes instead of one per tab.
    pub(crate) static CONTEXT: RefCell<WebContext> = RefCell::new(WebContext::new(profile_dir()));
}

/// The browser profile folder, which must not depend on where the exe is,
/// or every new download would start signed out with no site data.
fn profile_dir() -> Option<PathBuf> {
    if let Some(data) = crate::data_dir() {
        let dir = data.join("Profile");
        std::fs::create_dir_all(&dir).ok()?;
        return Some(dir);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    }?;
    let dir = base.join("RBz").join("Profile");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// The WebView2 profile folder (the one with "Local State" in it), where its
/// password database lives. WebView2 makes it inside the folder given to it.
pub fn webview2_user_data() -> Option<PathBuf> {
    profile_dir().map(|dir| dir.join("EBWebView"))
}

/// Engine backend built on the operating system's WebView, through wry:
/// WebKitGTK on Linux, WKWebView on macOS and WebView2 on Windows.
pub struct WryEngine {
    view: WebView,
    #[cfg_attr(not(windows), allow(dead_code))]
    events: Rc<dyn Fn(EngineEvent)>,
}

impl WryEngine {
    /// Creates a webview as a child of `parent`, placed at `bounds`.
    ///
    /// `on_event` is called on the UI thread whenever the page reports
    /// something, so the shell only wakes up when there is news.
    pub fn new<W: HasWindowHandle>(
        parent: &W,
        url: &str,
        bounds: Bounds,
        on_event: impl Fn(EngineEvent) + 'static,
    ) -> Result<Self, String> {
        let tx: Rc<dyn Fn(EngineEvent)> = Rc::new(on_event);
        let events = Rc::clone(&tx);
        let title_tx = Rc::clone(&tx);
        let window_tx = Rc::clone(&tx);
        let ipc_tx = Rc::clone(&tx);

        let view = CONTEXT
            .with_borrow_mut(|context| {
                WebViewBuilder::new_with_web_context(context)
                    .with_url(url)
                    .with_bounds(to_rect(bounds))
                    .with_focused(false)
                    .with_on_page_load_handler(move |event, url| {
                        let event = match event {
                            PageLoadEvent::Started => EngineEvent::LoadStarted(url),
                            PageLoadEvent::Finished => EngineEvent::LoadFinished(url),
                        };
                        tx(event);
                    })
                    .with_document_title_changed_handler(move |title| {
                        title_tx(EngineEvent::TitleChanged(title));
                    })
                    .with_initialization_script(SHORTCUT_SCRIPT)
                    .with_ipc_handler(move |request| {
                        let body = request.body();
                        if let Some(key) = body.strip_prefix("rbz-shortcut:") {
                            ipc_tx(EngineEvent::Shortcut(key.to_string()));
                        } else if let Some(count) = body.strip_prefix("rbz-find:") {
                            ipc_tx(EngineEvent::FindResult(count.parse().unwrap_or(0)));
                        } else if let Some(url) = body.strip_prefix("rbz-url:") {
                            ipc_tx(EngineEvent::UrlChanged(url.to_string()));
                        }
                    })
                    .with_new_window_req_handler(move |url, _features| {
                        window_tx(EngineEvent::NewWindowRequested(url));
                        NewWindowResponse::Deny
                    })
                    .with_browser_tuning()
                    .build_as_child(parent)
            })
            .map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        apply_languages(&view);

        #[cfg(windows)]
        if let Err(err) = crate::windows::install_request_filter(&view) {
            eprintln!("rbz: ad blocking unavailable: {err}");
        }
        #[cfg(windows)]
        crate::windows::enable_password_saving(&view);

        Ok(Self { view, events })
    }
}

/// WebView2 startup flags. They apply to the shared browser processes, so
/// every tab gets the same ones.
#[cfg(windows)]
const BROWSER_ARGS: &str = concat!(
    // wry's defaults: no mini menu, no SmartScreen lookups.
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,",
    // Don't keep whole previous pages alive in memory for the Back button.
    "BackForwardCache,",
    // Fewer processes and less memory: iframes from other sites (ads,
    // embeds, sign-in widgets) run inside the page's own process instead of
    // one process each, and no spare process is started ahead of time.
    "IsolateOrigins,site-per-process,SpareRendererForSitePerProcess",
    " --disable-site-isolation-trials",
    // Tabs on the same site share one process, and at most a few page
    // processes run at once; more tabs share them.
    " --process-per-site",
    " --renderer-process-limit=4",
    // Render on the fast graphics card on PCs that have two, for smooth
    // scrolling and video.
    " --force_high_performance_gpu",
);

pub(crate) trait BrowserTuning {
    fn with_browser_tuning(self) -> Self;
}

impl BrowserTuning for WebViewBuilder<'_> {
    #[cfg(windows)]
    fn with_browser_tuning(self) -> Self {
        use wry::WebViewBuilderExtWindows;
        let identity = crate::identity();
        let builder = match identity.languages.first() {
            // WebView2 takes the UI and Accept-Language locale as a browser argument.
            Some(lang) => {
                self.with_additional_browser_args(format!("{BROWSER_ARGS} --lang={lang}"))
            }
            None => self.with_additional_browser_args(BROWSER_ARGS),
        };
        with_user_agent(builder)
    }

    #[cfg(not(windows))]
    fn with_browser_tuning(self) -> Self {
        with_user_agent(self)
    }
}

/// Tells WebKitGTK the preferred languages. wry keeps the engine's context
/// to itself, so this reaches it through the view; the context is shared,
/// and setting it again for each new view costs nothing. The first load has
/// not gone out yet when this runs straight after the view is built.
#[cfg(target_os = "linux")]
pub(crate) fn apply_languages(view: &WebView) {
    use webkit2gtk::{WebContextExt, WebViewExt};
    use wry::WebViewExtUnix;
    let languages = &crate::identity().languages;
    if languages.is_empty() {
        return;
    }
    if let Some(context) = view.webview().context() {
        let tags: Vec<&str> = languages.iter().map(String::as_str).collect();
        context.set_preferred_languages(&tags);
    }
}

/// Applies the user agent override, if one was set.
fn with_user_agent(builder: WebViewBuilder<'_>) -> WebViewBuilder<'_> {
    match &crate::identity().user_agent {
        Some(ua) => builder.with_user_agent(ua.as_str()),
        None => builder,
    }
}

impl WryEngine {
    /// A webview showing part of the browser's own interface (such as the
    /// toolbar) from `html`. It can be drawn over pages, which the shell's
    /// own widgets cannot. The page sends commands with
    /// `window.ipc.postMessage('rbz-ui:<command>')`.
    pub fn new_ui<W: HasWindowHandle>(
        parent: &W,
        html: &str,
        bounds: Bounds,
        background: (u8, u8, u8),
        on_event: impl Fn(EngineEvent) + 'static,
    ) -> Result<Self, String> {
        let tx: Rc<dyn Fn(EngineEvent)> = Rc::new(on_event);
        let events = Rc::clone(&tx);
        let view = CONTEXT
            .with_borrow_mut(|context| {
                WebViewBuilder::new_with_web_context(context)
                    .with_html(html)
                    .with_bounds(to_rect(bounds))
                    .with_focused(false)
                    .with_visible(false)
                    .with_background_color((background.0, background.1, background.2, 255))
                    // Browser shortcuts work while the toolbar has focus too.
                    .with_initialization_script(SHORTCUT_SCRIPT)
                    .with_ipc_handler(move |request| {
                        let body = request.body();
                        if let Some(command) = body.strip_prefix("rbz-ui:") {
                            tx(EngineEvent::Ui(command.to_string()));
                        } else if let Some(key) = body.strip_prefix("rbz-shortcut:") {
                            tx(EngineEvent::Shortcut(key.to_string()));
                        }
                    })
                    .with_browser_tuning()
                    .build_as_child(parent)
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { view, events })
    }

    /// Runs a script in the page.
    pub fn run_script(&self, script: &str) {
        let _ = self.view.evaluate_script(script);
    }

    /// Adds `cookies` to the cookie jar shared by every tab, signing in to
    /// the sites they belong to. Returns how many were added (always 0 off
    /// Windows, where this isn't supported yet).
    pub fn add_cookies(&self, cookies: &[crate::Cookie]) -> usize {
        #[cfg(windows)]
        return crate::windows::add_cookies(&self.view, cookies);
        #[cfg(not(windows))]
        {
            let _ = cookies;
            0
        }
    }

    /// Puts this webview above its sibling webviews.
    pub fn bring_to_front(&self) {
        #[cfg(windows)]
        crate::windows::bring_to_front(&self.view);
    }
}

pub(crate) fn to_rect(b: Bounds) -> Rect {
    Rect {
        position: LogicalPosition::new(b.x, b.y).into(),
        size: LogicalSize::new(b.width.max(1.0), b.height.max(1.0)).into(),
    }
}

impl Engine for WryEngine {
    fn navigate(&self, url: &str) {
        let _ = self.view.load_url(url);
    }

    fn back(&self) {
        let _ = self.view.go_back();
    }

    fn forward(&self) {
        let _ = self.view.go_forward();
    }

    fn reload(&self) {
        let _ = self.view.reload();
    }

    fn focus(&self) {
        let _ = self.view.focus();
    }

    fn focus_parent(&self) {
        let _ = self.view.focus_parent();
    }

    fn set_visible(&self, visible: bool) {
        let _ = self.view.set_visible(visible);
        #[cfg(windows)]
        crate::windows::set_background(&self.view, !visible);
    }

    fn set_bounds(&self, bounds: Bounds) {
        let _ = self.view.set_bounds(to_rect(bounds));
    }

    fn current_url(&self) -> Option<String> {
        self.view.url().ok()
    }

    fn find(&self, query: &str, backwards: bool, restart: bool) {
        let script = format!(
            "{FIND_SCRIPT}({}, {backwards}, {restart});",
            js_string(query)
        );
        let _ = self.view.evaluate_script(&script);
    }

    fn set_zoom(&self, factor: f64) {
        let _ = self.view.zoom(factor);
    }

    fn pause_media(&self) {
        let _ = self.view.evaluate_script(PAUSE_SCRIPT);
    }

    #[cfg(windows)]
    fn capture(&self) -> bool {
        let events = Rc::clone(&self.events);
        crate::windows::capture_png(&self.view, move |png| events(EngineEvent::Snapshot(png)))
    }

    #[cfg(not(windows))]
    fn capture(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::js_string;

    #[test]
    fn escapes_js_strings() {
        assert_eq!(js_string("a\"b\\c\nd"), r#""a\"b\\c\nd""#);
        assert_eq!(js_string("</script>"), "\"</script>\"");
    }
}
