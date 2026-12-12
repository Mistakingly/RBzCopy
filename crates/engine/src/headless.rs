//! Pages that load out of sight, for scripts that read websites through the
//! local API. They share the browser's profile and WebView2 processes, so
//! they cost little memory, and they are dropped as soon as the job is done.

use std::cell::Cell;
use std::rc::Rc;

use raw_window_handle::HasWindowHandle;
use wry::{NewWindowResponse, WebView, WebViewBuilder};

use crate::Bounds;
use crate::wry_backend::{BrowserTuning, CONTEXT, to_rect};

/// What a headless page's script sends to Rust starts with this.
const PREFIX: &str = "rbz-api:";

/// What a headless page may load. Only Windows applies these; elsewhere
/// pages load everything and follow the ad-block setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestRules {
    pub images: bool,
    pub media: bool,
    pub fonts: bool,
    pub stylesheets: bool,
    /// Block ads and trackers: `None` follows the browser's setting.
    pub ads: Option<bool>,
}

impl RequestRules {
    /// Whether a request of this kind ("image", "media", ...) is refused.
    pub fn refuses(&self, kind: &str) -> bool {
        match kind {
            "image" => self.images,
            "media" => self.media,
            "font" => self.fonts,
            "stylesheet" => self.stylesheets,
            _ => false,
        }
    }
}

/// A page nobody sees. Its init script talks back with
/// `window.ipc.postMessage('rbz-api:' + text)`, which arrives at `on_message`.
/// On Windows, `on_message` also gets `{"t":"navstart"}` and
/// `{"t":"navdone",...}` for the page's own navigations.
pub struct HeadlessPage {
    view: WebView,
    rules: Rc<Cell<RequestRules>>,
}

impl HeadlessPage {
    /// Opens `url` in a webview inside `parent`. `init_script` runs at the
    /// start of every document the page loads (the top frame only).
    /// `visible` false hides it; true lets it render at full speed at
    /// `bounds`, which the caller should put outside the window's area.
    pub fn new<W: HasWindowHandle>(
        parent: &W,
        url: &str,
        bounds: Bounds,
        visible: bool,
        init_script: &str,
        rules: RequestRules,
        on_message: impl Fn(String) + 'static,
    ) -> Result<Self, String> {
        let on_message: Rc<dyn Fn(String)> = Rc::new(on_message);
        let rules = Rc::new(Cell::new(rules));
        #[cfg(any(windows, target_os = "linux"))]
        let report = Rc::clone(&on_message);
        let view = CONTEXT
            .with_borrow_mut(|context| {
                WebViewBuilder::new_with_web_context(context)
                    .with_url(url)
                    .with_bounds(to_rect(bounds))
                    .with_visible(visible)
                    .with_focused(false)
                    .with_initialization_script(init_script)
                    .with_ipc_handler(move |request| {
                        if let Some(text) = request.body().strip_prefix(PREFIX) {
                            on_message(text.to_string());
                        }
                    })
                    // Pop-ups go nowhere.
                    .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
                    .with_browser_tuning()
                    .build_as_child(parent)
            })
            .map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        crate::wry_backend::apply_languages(&view);

        #[cfg(windows)]
        {
            if let Err(err) = crate::windows::install_request_filter_with(&view, Rc::clone(&rules))
            {
                eprintln!("rbz: request filter unavailable for a headless page: {err}");
            }
            if let Err(err) = crate::windows::watch_navigation(&view, report) {
                eprintln!("rbz: navigation events unavailable for a headless page: {err}");
            }
        }
        #[cfg(target_os = "linux")]
        watch_navigation_gtk(&view, report);
        Ok(Self { view, rules })
    }

    /// Changes what the page may load from now on.
    pub fn set_rules(&self, rules: RequestRules) {
        self.rules.set(rules);
    }

    /// Moves the page within its parent window.
    pub fn set_bounds(&self, bounds: Bounds) {
        let _ = self.view.set_bounds(to_rect(bounds));
    }

    /// Raises the page above the other webviews in its window.
    pub fn bring_to_front(&self) {
        #[cfg(windows)]
        crate::windows::bring_to_front(&self.view);
        let _ = self.view.focus();
    }

    /// Runs a script in the page.
    pub fn run_script(&self, script: &str) {
        let _ = self.view.evaluate_script(script);
    }

    /// The page's current address.
    pub fn current_url(&self) -> Option<String> {
        self.view.url().ok()
    }
}

/// WebKitGTK's side of the navigation events that Windows reports in
/// `windows::watch_navigation`: the HTTP status once the main document
/// arrives, and failures to load it.
#[cfg(target_os = "linux")]
fn watch_navigation_gtk(view: &WebView, report: Rc<dyn Fn(String)>) {
    use webkit2gtk::{LoadEvent, NetworkError, URIResponseExt, WebResourceExt, WebViewExt};
    use wry::WebViewExtUnix;

    let webview = view.webview();
    let changed = Rc::clone(&report);
    webview.connect_load_changed(move |webview, event| match event {
        LoadEvent::Started => changed(r#"{"t":"navstart"}"#.to_string()),
        LoadEvent::Committed => {
            let status = webview
                .main_resource()
                .and_then(|r| r.response())
                .map_or(0, |r| r.status_code());
            changed(format!(
                r#"{{"t":"navdone","ok":true,"status":{status},"error":""}}"#
            ));
        }
        _ => {}
    });
    webview.connect_load_failed(move |_, _, _, error| {
        let reason = if error.matches(NetworkError::Cancelled) {
            "canceled".to_string()
        } else {
            error.message().to_string()
        };
        report(format!(
            r#"{{"t":"navdone","ok":false,"status":0,"error":{}}}"#,
            crate::js_string(&reason)
        ));
        false
    });
}
