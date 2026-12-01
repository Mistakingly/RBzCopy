//! Pages that load out of sight, for scripts that read websites through the
//! local API. They share the browser's profile and WebView2 processes, so
//! they cost little memory, and they are dropped as soon as the job is done.

use std::rc::Rc;

use raw_window_handle::HasWindowHandle;
use wry::{NewWindowResponse, WebView, WebViewBuilder};

use crate::Bounds;
use crate::wry_backend::{BrowserTuning, CONTEXT, to_rect};

/// What a headless page's script sends to Rust starts with this.
const PREFIX: &str = "rbz-api:";

/// A page nobody sees. Its init script talks back with
/// `window.ipc.postMessage('rbz-api:' + text)`, which arrives at `on_message`.
pub struct HeadlessPage {
    view: WebView,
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
        on_message: impl Fn(String) + 'static,
    ) -> Result<Self, String> {
        let on_message: Rc<dyn Fn(String)> = Rc::new(on_message);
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

        #[cfg(windows)]
        if let Err(err) = crate::windows::install_request_filter(&view) {
            eprintln!("rbz: ad blocking unavailable for a headless page: {err}");
        }
        Ok(Self { view })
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
