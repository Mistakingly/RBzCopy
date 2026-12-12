//! A local HTTP API for scripts: open a page out of sight, let its
//! JavaScript render, run a script in it and get the result back as JSON.
//!
//! The server listens on 127.0.0.1 only and every request needs the token
//! from `api-token.txt` in the RBz settings folder. It runs on its own
//! thread; the pages live on the UI thread (webviews are not `Send`), so the
//! two talk through [`Call`] messages. A page is created per request, shares
//! the browser's profile and WebView2 processes, and is destroyed as soon as
//! its result is sent, unless the request asks to keep it (`keep`), in which
//! case later requests can run scripts in it by name (`page`).

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use iced::futures::{Stream, StreamExt};
use rbz_engine::RequestRules;
use serde_json::{Value, json};

pub const DEFAULT_PORT: u16 = 9223;
/// Pages open at the same time (kept pages count too); more requests wait
/// their turn, so a script that fires many requests can't fill the memory.
/// `--max-pages N` or RBZ_MAX_PAGES changes it.
const DEFAULT_MAX_PAGES: usize = 4;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;
/// How long a kept page lives without requests, unless `keep_ms` says.
const DEFAULT_KEEP_MS: u64 = 60_000;
const MAX_KEEP_MS: u64 = 30 * 60_000;

/// A message between the API thread and the UI thread.
#[derive(Debug, Clone)]
pub enum Call {
    /// Open a new page (with the id `job.page`) for this job.
    Open(Arc<Job>),
    /// Run this job's script in the kept page `job.page`, without loading
    /// anything.
    Run(Arc<Job>),
    /// A page's script reported something (JSON text).
    Page(u64, String),
    /// Destroy a page; a job still running in it ends as canceled.
    Close(u64),
    /// Quit the app (headless mode only).
    Quit,
}

/// One scrape request.
#[derive(Debug)]
pub struct Job {
    /// The page the job runs in.
    pub page: u64,
    pub request: Request,
    /// How long the page may take, from when it is opened (the request's
    /// timeout minus the time spent waiting for a free page).
    pub timeout_ms: u64,
    reply: Mutex<Option<mpsc::Sender<Value>>>,
}

impl Job {
    /// Sends the answer for this job. Only the first answer counts.
    pub fn answer(&self, value: Value) {
        if let Some(tx) = self.reply.lock().ok().and_then(|mut r| r.take()) {
            let _ = tx.send(value);
        }
    }

    /// Whether the page should stay open once this job is done.
    pub fn keep(&self) -> bool {
        self.request.keep.is_some() || self.request.page.is_some()
    }
}

/// An error answer with a machine-readable `code` (see docs/API.md).
pub fn error(code: &str, message: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "error": message.into()})
}

/// Whether a page that was asked to stay open still should after this
/// answer: yes when it loaded and only the user's script failed.
pub fn keeps_page(answer: &Value) -> bool {
    answer.get("ok") == Some(&Value::Bool(true))
        || answer.get("code").and_then(Value::as_str) == Some("script")
}

/// What a script asks for. See docs/API.md for the meaning of each field.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// The page to open; `None` when running in a kept page.
    pub url: Option<String>,
    /// A kept page to run the script in, instead of opening `url`.
    pub page: Option<String>,
    /// Keep the page opened for `url` under this name.
    pub keep: Option<String>,
    /// Close a kept page after this long without requests.
    pub keep_ms: Option<u64>,
    pub script: Option<String>,
    pub wait_until: WaitUntil,
    pub wait_for: Option<String>,
    pub wait_ms: u64,
    pub timeout_ms: u64,
    pub html: bool,
    pub text: bool,
    /// A name the caller picks, for `POST /cancel`.
    pub request_id: Option<String>,
    /// Show the page in a window when it hits a bot check, so someone can
    /// pass it, instead of failing.
    pub show_bot_check: bool,
    /// What `alert`, `confirm` and `prompt` answer: true accepts them
    /// (`confirm` returns true, `prompt` its default text), false dismisses
    /// them (`confirm` returns false, `prompt` null).
    pub accept_dialogs: bool,
    /// Resource kinds to refuse and whether to block ads.
    pub rules: RequestRules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    DomContentLoaded,
    Load,
    NetworkIdle,
}

/// Names for kept pages and request ids: short and plain.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

impl Request {
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let str_field = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        };
        let num = |name: &str| value.get(name).and_then(Value::as_u64);
        let flag = |name: &str| value.get(name).and_then(Value::as_bool).unwrap_or(false);
        let name_field = |name: &str| -> Result<Option<String>, String> {
            match str_field(name) {
                Some(n) if !valid_name(&n) => Err(format!(
                    "\"{name}\" must be 1-64 letters, digits, '-', '_', '.' or ':'"
                )),
                other => Ok(other),
            }
        };
        let url = str_field("url");
        let page = name_field("page")?;
        let keep = name_field("keep")?;
        match (&url, &page) {
            (None, None) => return Err("\"url\" (or \"page\", a kept page) is required".into()),
            (Some(_), Some(_)) => {
                return Err(
                    "give either \"url\" (open a page) or \"page\" (use a kept page), not both"
                        .into(),
                );
            }
            (None, Some(_)) if keep.is_some() => {
                return Err("\"keep\" goes with \"url\"; a \"page\" is already kept".into());
            }
            _ => {}
        }
        if let Some(url) = &url
            && !(url.starts_with("http://") || url.starts_with("https://"))
        {
            return Err("\"url\" must start with http:// or https://".into());
        }
        let wait_until = match str_field("wait_until").as_deref() {
            None | Some("load") => WaitUntil::Load,
            Some("domcontentloaded") => WaitUntil::DomContentLoaded,
            Some("networkidle") => WaitUntil::NetworkIdle,
            Some(other) => {
                return Err(format!(
                    "unknown wait_until \"{other}\" (use load, domcontentloaded or networkidle)"
                ));
            }
        };
        let show_bot_check = match str_field("on_bot_check").as_deref() {
            None | Some("fail") => false,
            Some("show") => true,
            Some(other) => {
                return Err(format!(
                    "unknown on_bot_check \"{other}\" (use fail or show)"
                ));
            }
        };
        let accept_dialogs = match str_field("on_dialog").as_deref() {
            None | Some("dismiss") => false,
            Some("accept") => true,
            Some(other) => {
                return Err(format!(
                    "unknown on_dialog \"{other}\" (use dismiss or accept)"
                ));
            }
        };
        let mut rules = RequestRules {
            ads: value.get("block_ads").and_then(Value::as_bool),
            ..RequestRules::default()
        };
        match value.get("block") {
            None | Some(Value::Null) => {}
            Some(Value::Array(kinds)) => {
                for kind in kinds {
                    match kind.as_str() {
                        Some("image" | "images") => rules.images = true,
                        Some("media") => rules.media = true,
                        Some("font" | "fonts") => rules.fonts = true,
                        Some("stylesheet" | "stylesheets") => rules.stylesheets = true,
                        _ => {
                            return Err(format!(
                                "unknown block kind {kind} (use image, media, font or stylesheet)"
                            ));
                        }
                    }
                }
            }
            Some(_) => return Err("\"block\" must be a list, like [\"image\", \"font\"]".into()),
        }
        Ok(Self {
            url,
            page,
            keep,
            keep_ms: num("keep_ms").map(|ms| ms.clamp(1_000, MAX_KEEP_MS)),
            script: str_field("script"),
            wait_until,
            wait_for: str_field("wait_for"),
            wait_ms: num("wait_ms").unwrap_or(0).min(MAX_TIMEOUT_MS),
            timeout_ms: num("timeout_ms")
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(1_000, MAX_TIMEOUT_MS),
            html: flag("html"),
            text: flag("text"),
            request_id: name_field("request_id")?,
            show_bot_check,
            accept_dialogs,
            rules,
        })
    }

    /// The script that drives the page: it runs at the start of every
    /// document the page loads, waits as asked, then says it is ready.
    /// `timeout_ms` is how long the page has left.
    pub fn driver_script(&self, timeout_ms: u64) -> String {
        let config = json!({
            "waitUntil": match self.wait_until {
                WaitUntil::DomContentLoaded => "domcontentloaded",
                WaitUntil::Load => "load",
                WaitUntil::NetworkIdle => "networkidle",
            },
            "waitFor": self.wait_for,
            "waitMs": self.wait_ms,
            "timeout": timeout_ms,
            "html": self.html,
            "text": self.text,
            "showBotCheck": self.show_bot_check,
            "acceptDialogs": self.accept_dialogs,
        });
        DRIVER_SCRIPT.replace("__CONFIG__", &config.to_string())
    }

    /// Whether the page's text and HTML go into the answer: a run in a
    /// kept page uses its own request's flags, not the opening request's.
    pub fn output_flags(&self) -> String {
        format!(
            "window.rbz && (window.rbz.__out = {{ html: {}, text: {}, acceptDialogs: {} }});",
            self.html, self.text, self.accept_dialogs
        )
    }
}

/// Runs inside the page before any of its own scripts. Every answer it
/// sends carries `run`: 0 for the page's own load, else the number of the
/// script run, so RBz can ignore answers from runs it gave up on.
const DRIVER_SCRIPT: &str = r#"
(function () {
  if (window.top !== window) return;
  var cfg = __CONFIG__;
  function post(msg) { window.ipc.postMessage('rbz-api:' + JSON.stringify(msg)); }
  // The engine's own error page (DNS, refused, TLS...): nothing to scrape.
  if (/^chrome-error:/.test(location.href)) { post({ t: 'errorpage' }); return; }
  post({ t: 'alive' });
  // The page is out of sight; make it behave as if it were in front.
  try {
    Object.defineProperty(Document.prototype, 'hidden', { get: function () { return false; }, configurable: true });
    Object.defineProperty(Document.prototype, 'visibilityState', { get: function () { return 'visible'; }, configurable: true });
  } catch (e) {}
  // Dialogs never block: they are answered as the request's on_dialog says
  // and listed in the answer's "dialogs".
  var dialogs = [];
  function dialog(type, message) {
    var accept = !!((window.rbz && window.rbz.__out) || cfg).acceptDialogs;
    dialogs.push({ type: type, message: String(message === undefined ? '' : message).slice(0, 1000), accepted: accept });
    return accept;
  }
  window.alert = function (message) { dialog('alert', message); };
  window.confirm = function (message) { return dialog('confirm', message); };
  window.prompt = function (message, value) {
    return dialog('prompt', message) ? (value === undefined ? '' : String(value)) : null;
  };
  window.print = function () {};

  // Requests in flight, for wait_until "networkidle".
  var inflight = 0, last = Date.now();
  function bump(d) { inflight += d; last = Date.now(); }
  if (window.fetch) {
    var fetch0 = window.fetch;
    window.fetch = function () {
      bump(1);
      var p = fetch0.apply(this, arguments);
      p.then(function () { bump(-1); }, function () { bump(-1); });
      return p;
    };
  }
  var send0 = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.send = function () {
    var ended = false;
    function end() { if (!ended) { ended = true; bump(-1); } }
    bump(1);
    this.addEventListener('loadend', end);
    try { return send0.apply(this, arguments); } catch (e) { end(); throw e; }
  };
  try {
    new PerformanceObserver(function () { last = Date.now(); }).observe({ type: 'resource', buffered: true });
  } catch (e) {}

  function fail(code, message) { var e = new Error(message); e.rbzCode = code; return e; }
  function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
  function waitFor(selector, ms) {
    var end = Date.now() + (ms || cfg.timeout);
    return new Promise(function (resolve, reject) {
      (function poll() {
        var el = document.querySelector(selector);
        if (el) return resolve(el);
        if (Date.now() > end) return reject(fail('wait_for', 'timed out waiting for ' + selector));
        setTimeout(poll, 100);
      })();
    });
  }
  function idle(quietMs) {
    quietMs = quietMs || 500;
    return new Promise(function (resolve) {
      (function poll() {
        if (inflight <= 0 && Date.now() - last >= quietMs) return resolve();
        setTimeout(poll, 100);
      })();
    });
  }
  function event(target, name, done) {
    return new Promise(function (resolve) {
      if (done()) return resolve();
      target.addEventListener(name, function () { resolve(); }, { once: true });
    });
  }
  function toJson(v) {
    if (v === undefined) return null;
    if (typeof Element !== 'undefined' && v instanceof Element) return v.outerHTML;
    if (v && typeof v === 'object' && typeof v.length === 'number' && typeof v.item === 'function') {
      return Array.prototype.map.call(v, function (n) { return n.outerHTML !== undefined ? n.outerHTML : n.textContent; });
    }
    try { return JSON.parse(JSON.stringify(v)); } catch (e) { return String(v); }
  }
  // The main document's HTTP status, where the engine tells it.
  function status() {
    try {
      var nav = performance.getEntriesByType('navigation')[0];
      if (nav && nav.responseStatus) return nav.responseStatus;
    } catch (e) {}
    return null;
  }
  function page(msg) {
    var out = window.rbz.__out || cfg;
    msg.url = location.href;
    msg.title = document.title;
    msg.status = status();
    if (out.html) msg.html = document.documentElement ? document.documentElement.outerHTML : '';
    if (out.text) msg.text = document.body ? document.body.innerText : '';
    if (dialogs.length) msg.dialogs = dialogs.splice(0);
    return msg;
  }
  function failed(run, e, code) {
    return page({ t: 'done', run: run, ok: false, code: (e && e.rbzCode) || code, error: String((e && e.message) || e) });
  }

  window.rbz = {
    sleep: sleep,
    waitFor: waitFor,
    idle: idle,
    // Called by the user's script, which RBz injects once the page is ready.
    __start: function (id) { window.rbz.__started = id; },
    __finish: function (run, promise) {
      Promise.resolve(promise).then(function (v) {
        post(page({ t: 'done', run: run, ok: true, result: toJson(v) }));
      }, function (e) {
        post(failed(run, e, 'script'));
      });
    },
  };

  // Cloudflare-style bot checks show an interstitial and then load the real
  // page by themselves; wait for that instead of scraping the check.
  function botCheckPassed() {
    var end = Date.now() + Math.max(500, cfg.timeout - 1000);
    var told = false;
    return new Promise(function (resolve, reject) {
      (function poll() {
        if (!/^(just a moment|checking your browser|attention required)/i.test(document.title)) return resolve();
        if (!told) { told = true; post({ t: 'botcheck' }); }
        if (Date.now() > end) {
          return reject(fail('bot_check', cfg.showBotCheck
            ? 'the site\'s bot check was not passed in time'
            : 'stuck on the site\'s bot check; pass it once in RBz with the same profile, or ask with "on_bot_check": "show"'));
        }
        setTimeout(poll, 250);
      })();
    });
  }

  var ready = cfg.waitUntil === 'domcontentloaded'
    ? event(document, 'DOMContentLoaded', function () { return document.readyState !== 'loading'; })
    : event(window, 'load', function () { return document.readyState === 'complete'; });
  ready
    .then(botCheckPassed)
    .then(function () { if (cfg.waitUntil === 'networkidle') return idle(500); })
    .then(function () { if (cfg.waitFor) return waitFor(cfg.waitFor, Math.max(500, cfg.timeout - 1000)); })
    .then(function () { if (cfg.waitMs) return sleep(cfg.waitMs); })
    .then(function () { post({ t: 'ready' }); }, function (e) {
      post(failed(0, e, 'wait_for'));
    });
})();
"#;

/// The user's script, wrapped so its result (or error) comes back. `as_body`
/// false treats the script as an expression (`document.title`), true as a
/// function body (`const x = ...; return x`). A wrapper that doesn't parse
/// never calls `__start`, which [`probe_script`] notices.
pub fn user_script(script: &str, run: u32, as_body: bool) -> String {
    let inner = if as_body {
        format!("(async function () {{\n{script}\n}}).call(window)")
    } else {
        format!("(async function () {{ return (\n{script}\n); }}).call(window)")
    };
    format!("window.rbz.__start({run}); window.rbz.__finish({run}, {inner});")
}

/// Runs when there is no script: reports the page as it is.
pub fn no_script(run: u32) -> String {
    format!("window.rbz.__start({run}); window.rbz.__finish({run}, null);")
}

/// Runs right after [`user_script`]: tells RBz if that script failed to
/// parse, or if the page has no driver (it navigated somewhere RBz can't
/// script, such as an error page).
pub fn probe_script(run: u32) -> String {
    format!(
        "(function () {{ var t = !window.rbz ? 'nodriver' : window.rbz.__started !== {run} ? 'unparsed' : null; \
         if (t) window.ipc.postMessage('rbz-api:' + JSON.stringify({{ t: t, run: {run} }})); }})();"
    )
}

// ---------------------------------------------------------------------------
// The channel from the API thread (and page callbacks) to the UI.

struct Channel {
    tx: UnboundedSender<Call>,
    rx: Mutex<Option<UnboundedReceiver<Call>>>,
}

fn channel() -> &'static Channel {
    static CHANNEL: OnceLock<Channel> = OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = unbounded();
        Channel {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    })
}

/// Sends a call to the UI thread.
pub fn send(call: Call) {
    let _ = channel().tx.unbounded_send(call);
}

/// Calls for the UI thread, for an iced subscription.
pub fn calls() -> impl Stream<Item = Call> {
    let rx = channel().rx.lock().ok().and_then(|mut rx| rx.take());
    iced::futures::stream::iter(rx).flatten()
}

// ---------------------------------------------------------------------------
// The HTTP server.

static ENABLED: AtomicBool = AtomicBool::new(false);
static HEADLESS: AtomicBool = AtomicBool::new(false);
/// Set once the window exists and jobs can run.
static READY: AtomicBool = AtomicBool::new(false);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Turns the API on or off. The server starts listening the first time it
/// is turned on and then stays, answering 503 while off. Returns the port it
/// listens on, or why it can't listen.
pub fn set_enabled(on: bool, headless: bool) -> Result<u16, String> {
    ENABLED.store(on, Ordering::SeqCst);
    HEADLESS.store(headless, Ordering::SeqCst);
    static LISTENING: OnceLock<Result<u16, String>> = OnceLock::new();
    if !on {
        return LISTENING.get().cloned().unwrap_or(Ok(0));
    }
    LISTENING.get_or_init(listen).clone()
}

/// Whether the API is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}

/// Says the API can run jobs now: `/health` reports `ready`, and one JSON
/// line goes to stdout for a program that started RBz and waits for it.
pub fn announce_ready(port: u16) {
    if READY.swap(true, Ordering::SeqCst) {
        return;
    }
    let line = json!({
        "event": "ready",
        "port": port,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "data_dir": rbz_engine::data_dir().map(|d| d.display().to_string()),
    });
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    eprintln!("rbz: API ready on http://127.0.0.1:{port}");
}

/// The port to listen on: `--api-port N`, then RBZ_API_PORT, then 9223.
/// 0 picks a free port; the ready line says which.
pub fn port() -> u16 {
    crate::arg_value("--api-port")
        .or_else(|| std::env::var("RBZ_API_PORT").ok())
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Pages open at once: `--max-pages N`, then RBZ_MAX_PAGES, then 4.
pub fn max_pages() -> usize {
    static MAX: OnceLock<usize> = OnceLock::new();
    *MAX.get_or_init(|| {
        crate::arg_value("--max-pages")
            .or_else(|| std::env::var("RBZ_MAX_PAGES").ok())
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(DEFAULT_MAX_PAGES)
            .clamp(1, 16)
    })
}

/// The secret every request must carry. Read from RBZ_API_TOKEN, else from
/// `api-token.txt` in the settings folder, which is made on first use.
pub fn token() -> String {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN
        .get_or_init(|| {
            if let Ok(token) = std::env::var("RBZ_API_TOKEN")
                && !token.trim().is_empty()
            {
                return token.trim().to_string();
            }
            let path = crate::config_dir().map(|d| d.join("api-token.txt"));
            if let Some(token) = path
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|t| t.trim().to_string())
                .filter(|t| t.len() >= 16)
            {
                return token;
            }
            let token = new_token();
            if let Some(path) = path {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                let _ = std::fs::write(path, &token);
            }
            token
        })
        .clone()
}

/// 32 random hex characters. std's hasher keys come from the OS's random
/// source, which is plenty for a local secret.
fn new_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(i);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        hasher.write_u32(std::process::id());
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

/// Binds the port and starts answering on a thread of its own.
fn listen() -> Result<u16, String> {
    let port = port();
    let server = tiny_http::Server::http(("127.0.0.1", port))
        .map_err(|err| format!("could not listen on 127.0.0.1:{port}: {err}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .map_or(port, |addr| addr.port());
    eprintln!("rbz: API listening on http://127.0.0.1:{port}");
    std::thread::spawn(move || {
        let token = token();
        for request in server.incoming_requests() {
            let token = token.clone();
            std::thread::spawn(move || handle(request, &token));
        }
    });
    std::thread::spawn(close_idle_pages);
    Ok(port)
}

fn respond(request: tiny_http::Request, status: u16, body: Value) {
    let header =
        tiny_http::Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    let response = tiny_http::Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(header);
    let _ = request.respond(response);
}

fn header<'a>(request: &'a tiny_http::Request, name: &str) -> Option<&'a str> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

/// The request's JSON body (POST) or query fields (GET).
fn body(
    request: &mut tiny_http::Request,
    query: &HashMap<String, String>,
) -> Result<Value, String> {
    if *request.method() != tiny_http::Method::Post {
        return Ok(query_to_json(query));
    }
    let mut text = String::new();
    request
        .as_reader()
        .read_to_string(&mut text)
        .map_err(|_| "could not read the body".to_string())?;
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|err| format!("body is not JSON: {err}"))
}

fn handle(mut request: tiny_http::Request, token: &str) {
    if !ENABLED.load(Ordering::SeqCst) {
        return respond(request, 503, error("disabled", "the API is turned off"));
    }
    // Web pages may not call the API: a browser always sends Origin on
    // cross-site requests, and a Host other than localhost means a DNS
    // rebinding attempt.
    if header(&request, "Origin").is_some() {
        return respond(
            request,
            403,
            error("forbidden", "requests from web pages are not allowed"),
        );
    }
    let host_ok = header(&request, "Host").is_none_or(|h| {
        let name = h.rsplit_once(':').map_or(h, |(name, _)| name);
        matches!(name, "127.0.0.1" | "localhost" | "[::1]")
    });
    if !host_ok {
        return respond(request, 403, error("forbidden", "bad Host header"));
    }

    let (path, query) = match request.url().split_once('?') {
        Some((path, query)) => (path.to_string(), parse_query(query)),
        None => (request.url().to_string(), HashMap::new()),
    };
    let given = header(&request, "Authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
        .or_else(|| header(&request, "X-RBz-Token"))
        .map(str::to_string)
        .or_else(|| query.get("token").cloned());
    if path == "/" || path == "/health" {
        return respond(
            request,
            200,
            json!({
                "ok": true,
                "name": "rbz",
                "version": env!("CARGO_PKG_VERSION"),
                "ready": READY.load(Ordering::SeqCst),
                "headless": HEADLESS.load(Ordering::SeqCst),
                "max_pages": max_pages(),
            }),
        );
    }
    if !given.is_some_and(|g| constant_time_eq(g.trim(), token)) {
        return respond(
            request,
            401,
            error(
                "unauthorized",
                "missing or wrong token (see api-token.txt in the RBz settings folder)",
            ),
        );
    }

    let method = request.method().clone();
    let post = method == tiny_http::Method::Post;
    let get = method == tiny_http::Method::Get;
    match path.as_str() {
        "/shutdown" if post => {
            if HEADLESS.load(Ordering::SeqCst) {
                respond(request, 200, json!({"ok": true}));
                send(Call::Quit);
            } else {
                respond(
                    request,
                    403,
                    error("forbidden", "only a headless RBz can be shut down"),
                );
            }
        }
        "/scrape" if post || get => {
            let request_json = match body(&mut request, &query) {
                Ok(value) => value,
                Err(err) => return respond(request, 400, error("bad_request", err)),
            };
            match Request::from_json(&request_json) {
                Ok(job) => {
                    let (status, value) = run(job);
                    respond(request, status, value);
                }
                Err(err) => respond(request, 400, error("bad_request", err)),
            }
        }
        "/close" if post => {
            let name = body(&mut request, &query)
                .ok()
                .and_then(|b| b.get("page").and_then(Value::as_str).map(str::to_string));
            match name {
                Some(name) => {
                    let closed = close_kept(&name);
                    respond(request, 200, json!({"ok": true, "closed": closed}));
                }
                None => respond(request, 400, error("bad_request", "\"page\" is required")),
            }
        }
        "/cancel" if post => {
            let id = body(&mut request, &query).ok().and_then(|b| {
                b.get("request_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            match id {
                Some(id) => {
                    let canceled = cancel(&id);
                    respond(request, 200, json!({"ok": true, "canceled": canceled}));
                }
                None => respond(
                    request,
                    400,
                    error("bad_request", "\"request_id\" is required"),
                ),
            }
        }
        "/pages" if get => respond(request, 200, json!({"ok": true, "pages": kept_pages()})),
        _ => respond(
            request,
            404,
            error(
                "not_found",
                "unknown endpoint (use POST /scrape, /close, /cancel or GET /pages)",
            ),
        ),
    }
}

/// The HTTP status for an answer, from its code.
fn http_status(answer: &Value) -> u16 {
    match answer.get("code").and_then(Value::as_str) {
        None => 200,
        Some("timeout") => 504,
        Some("busy") => 503,
        Some("no_page") => 404,
        Some("canceled") => 409,
        Some("internal") => 500,
        // The page answered, but loading it or the script failed; still a
        // valid answer.
        Some(_) => 200,
    }
}

/// Runs one request and waits for its answer.
fn run(request: Request) -> (u16, Value) {
    let started = Instant::now();
    let deadline = started + Duration::from_millis(request.timeout_ms);
    // Listed for /cancel from the start, so a request still waiting for a
    // page can be canceled too.
    let Some(tracked) = Tracked::new(request.request_id.clone()) else {
        return (
            400,
            error("bad_request", "that request_id is already running"),
        );
    };
    let mut value = match request.page.clone() {
        Some(name) => run_in_kept(&name, request, deadline, &tracked.0),
        None => run_in_new(request, deadline, &tracked.0),
    };
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "elapsed_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
    }
    (http_status(&value), value)
}

fn busy() -> Value {
    error(
        "busy",
        "timed out waiting for a free page (too many requests at once)",
    )
}

fn canceled() -> Value {
    error("canceled", "the request was canceled")
}

/// The error for a wait that didn't get its place.
fn not_placed(waited: Waited) -> Value {
    match waited {
        Waited::Timeout => busy(),
        Waited::Canceled => canceled(),
    }
}

fn timed_out(timeout_ms: u64) -> Value {
    error("timeout", format!("timed out after {timeout_ms} ms"))
}

/// Opens a page for `request`, and keeps it if asked.
fn run_in_new(request: Request, deadline: Instant, pending: &Pending) -> Value {
    let total_ms = request.timeout_ms;
    let slot = match slots().acquire(deadline, &|| pending.is_canceled()) {
        Ok(slot) => slot,
        Err(waited) => return not_placed(waited),
    };
    let page = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let keep = request.keep.clone();
    let keep_ms = request.keep_ms.unwrap_or(DEFAULT_KEEP_MS);
    let timeout_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(1) as u64;
    let (job, rx) = new_job(page, request, timeout_ms);
    if !pending.start(&job) {
        return canceled();
    }
    send(Call::Open(job));
    let mut value = wait(&rx, deadline, total_ms);
    // The engine swaps an address it refuses to load (such as a blocked
    // port) for a blank page.
    if value
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|u| u == "about:blank" || u.starts_with("chrome-error:"))
    {
        value = error(
            "navigation",
            "the page did not load (the engine refused the address)",
        );
    }
    match keep {
        Some(name) if keeps_page(&value) => {
            let old = lock(kept()).insert(
                name,
                Kept {
                    page,
                    turn: Arc::new(Semaphore::new(1)),
                    last_used: Instant::now(),
                    keep_ms,
                    waiting: 0,
                    _slot: slot,
                },
            );
            if let Some(old) = old {
                send(Call::Close(old.page));
            }
        }
        // Not kept: the UI thread drops the page when it answers; this
        // covers timeouts and cancels, where it hasn't.
        _ => send(Call::Close(page)),
    }
    value
}

/// Runs `request`'s script in the kept page `name`, one request at a time.
fn run_in_kept(name: &str, request: Request, deadline: Instant, pending: &Pending) -> Value {
    let total_ms = request.timeout_ms;
    let no_page = || {
        error(
            "no_page",
            format!("no kept page named \"{name}\" (it was closed or expired)"),
        )
    };
    // Count as waiting so the page doesn't expire while this request queues.
    let (page, turn) = {
        let mut pages = lock(kept());
        let Some(kept) = pages.get_mut(name) else {
            return no_page();
        };
        kept.waiting += 1;
        (kept.page, Arc::clone(&kept.turn))
    };
    let done_waiting = |touch: bool| {
        if let Some(kept) = lock(kept()).get_mut(name)
            && kept.page == page
        {
            kept.waiting -= 1;
            if touch {
                kept.last_used = Instant::now();
            }
        }
    };
    let _turn = match turn.acquire(deadline, &|| pending.is_canceled()) {
        Ok(turn) => turn,
        Err(waited) => {
            done_waiting(false);
            return not_placed(waited);
        }
    };
    {
        let mut pages = lock(kept());
        match pages.get_mut(name) {
            Some(kept) if kept.page == page => {
                if let Some(ms) = request.keep_ms {
                    kept.keep_ms = ms;
                }
            }
            _ => return no_page(),
        }
    }
    let timeout_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .max(1) as u64;
    let (job, rx) = new_job(page, request, timeout_ms);
    if !pending.start(&job) {
        // Canceled just now, before the script started: the page is fine.
        done_waiting(true);
        return canceled();
    }
    send(Call::Run(job));
    let value = wait(&rx, deadline, total_ms);
    done_waiting(true);
    if !keeps_page(&value) {
        // A timed-out or canceled script may still be running (or stuck);
        // start the next request on a fresh page instead.
        let mut pages = lock(kept());
        if pages.get(name).is_some_and(|k| k.page == page) {
            pages.remove(name);
        }
        send(Call::Close(page));
    }
    value
}

fn new_job(page: u64, request: Request, timeout_ms: u64) -> (Arc<Job>, mpsc::Receiver<Value>) {
    let (tx, rx) = mpsc::channel();
    let job = Arc::new(Job {
        page,
        request,
        timeout_ms,
        reply: Mutex::new(Some(tx)),
    });
    (job, rx)
}

fn wait(rx: &mpsc::Receiver<Value>, deadline: Instant, timeout_ms: u64) -> Value {
    match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(value) => value,
        Err(_) => timed_out(timeout_ms),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Kept pages and running requests.

/// A page kept open between requests.
struct Kept {
    page: u64,
    /// One request at a time.
    turn: Arc<Semaphore>,
    last_used: Instant,
    keep_ms: u64,
    /// Requests waiting for or running in the page.
    waiting: usize,
    /// The page counts as one of the open pages until it closes.
    _slot: Permit,
}

fn kept() -> &'static Mutex<HashMap<String, Kept>> {
    static KEPT: OnceLock<Mutex<HashMap<String, Kept>>> = OnceLock::new();
    KEPT.get_or_init(Default::default)
}

/// Closes the kept page `name`; a request running in it ends as canceled.
fn close_kept(name: &str) -> bool {
    let removed = lock(kept()).remove(name);
    if let Some(kept) = &removed {
        send(Call::Close(kept.page));
    }
    removed.is_some()
}

fn kept_pages() -> Value {
    let pages = lock(kept());
    let mut list: Vec<Value> = pages
        .iter()
        .map(|(name, k)| {
            json!({
                "page": name,
                "busy": k.waiting > 0,
                "idle_ms": k.last_used.elapsed().as_millis() as u64,
                "keep_ms": k.keep_ms,
            })
        })
        .collect();
    list.sort_by(|a, b| a["page"].as_str().cmp(&b["page"].as_str()));
    Value::Array(list)
}

/// Closes kept pages nobody used for their `keep_ms`, so a forgotten page
/// can't hold one of the page places forever.
fn close_idle_pages() {
    loop {
        std::thread::sleep(Duration::from_millis(500));
        let expired: Vec<Kept> = {
            let mut pages = lock(kept());
            let names: Vec<String> = pages
                .iter()
                .filter(|(_, k)| {
                    k.waiting == 0 && k.last_used.elapsed() >= Duration::from_millis(k.keep_ms)
                })
                .map(|(name, _)| name.clone())
                .collect();
            names.iter().filter_map(|n| pages.remove(n)).collect()
        };
        for page in expired {
            send(Call::Close(page.page));
        }
    }
}

/// A request that can be canceled: waiting for a page, then running.
#[derive(Default)]
struct Pending {
    canceled: AtomicBool,
    /// The job, once it has a page.
    job: Mutex<Option<Arc<Job>>>,
}

impl Pending {
    fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }

    /// Notes that `job` starts now; false if the request was canceled first.
    fn start(&self, job: &Arc<Job>) -> bool {
        let mut slot = lock(&self.job);
        if self.is_canceled() {
            return false;
        }
        *slot = Some(Arc::clone(job));
        true
    }

    fn cancel(&self) {
        let job = {
            let slot = lock(&self.job);
            self.canceled.store(true, Ordering::SeqCst);
            slot.clone()
        };
        if let Some(job) = job {
            job.answer(canceled());
        }
        // Wake requests waiting for a page so they see it.
        slots().freed.notify_all();
        for kept in lock(kept()).values() {
            kept.turn.freed.notify_all();
        }
    }
}

/// Requests in flight by their `request_id`, for `POST /cancel`.
fn running() -> &'static Mutex<HashMap<String, Arc<Pending>>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, Arc<Pending>>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// Lists a request under its id (if it has one) while it waits and runs.
struct Tracked(Arc<Pending>, Option<String>);

impl Tracked {
    /// `None` when another running request has the same id.
    fn new(id: Option<String>) -> Option<Self> {
        let pending = Arc::new(Pending::default());
        let Some(id) = id else {
            return Some(Tracked(pending, None));
        };
        let mut running = lock(running());
        if running.contains_key(&id) {
            return None;
        }
        running.insert(id.clone(), Arc::clone(&pending));
        Some(Tracked(pending, Some(id)))
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(id) = &self.1 {
            lock(running()).remove(id);
        }
    }
}

/// Ends the request with this id now, whether it is still waiting for a
/// page or running; its page is closed.
fn cancel(id: &str) -> bool {
    let pending = lock(running()).get(id).cloned();
    match pending {
        Some(pending) => {
            pending.cancel();
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Waiting for a free page.

/// A counter of free places that waits up to a deadline.
struct Semaphore {
    used: Mutex<usize>,
    freed: Condvar,
    max: usize,
}

/// Why a wait for a place ended without one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waited {
    Timeout,
    Canceled,
}

/// One taken place; given back when dropped.
struct Permit(Arc<Semaphore>);

impl Semaphore {
    fn new(max: usize) -> Self {
        Self {
            used: Mutex::new(0),
            freed: Condvar::new(),
            max,
        }
    }

    /// Takes a place, waiting until `deadline` at most, or until
    /// `canceled` says to stop.
    fn acquire(
        self: &Arc<Self>,
        deadline: Instant,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Permit, Waited> {
        let mut used = lock(&self.used);
        loop {
            if canceled() {
                return Err(Waited::Canceled);
            }
            if *used < self.max {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Waited::Timeout);
            }
            // Wake now and then too, in case a cancel's wake-up was missed.
            used = self
                .freed
                .wait_timeout(used, left.min(Duration::from_millis(200)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        *used += 1;
        Ok(Permit(Arc::clone(self)))
    }
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Permit")
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut used = lock(&self.0.used);
        *used -= 1;
        self.0.freed.notify_all();
    }
}

/// The places for open pages, [`max_pages`] of them.
fn slots() -> &'static Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SLOTS.get_or_init(|| Arc::new(Semaphore::new(max_pages())))
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((percent_decode(key)?, percent_decode(value)?))
        })
        .collect()
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len()
                && let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok()) =>
            {
                out.push(byte);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// GET /scrape?url=...&script=... takes the same fields as the JSON body.
fn query_to_json(query: &HashMap<String, String>) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in query {
        let value = match key.as_str() {
            "wait_ms" | "timeout_ms" | "keep_ms" => {
                value.parse::<u64>().map(Value::from).unwrap_or(Value::Null)
            }
            "html" | "text" | "block_ads" => {
                Value::Bool(matches!(value.as_str(), "1" | "true" | "yes" | ""))
            }
            "block" => value
                .split(',')
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .map(|kind| Value::String(kind.to_string()))
                .collect(),
            _ => Value::String(value.clone()),
        };
        map.insert(key.clone(), value);
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_requests() {
        let r = Request::from_json(&json!({"url": "https://dpm.lol", "script": "document.title", "wait_until": "networkidle", "html": true})).unwrap();
        assert_eq!(r.wait_until, WaitUntil::NetworkIdle);
        assert!(r.html && !r.text);
        assert_eq!(r.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert_eq!(r.rules, RequestRules::default());
        assert!(Request::from_json(&json!({})).is_err());
        assert!(Request::from_json(&json!({"url": "file:///c:/x"})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "wait_until": "soon"})).is_err());
        assert!(
            r.driver_script(5000)
                .contains("\"waitUntil\":\"networkidle\"")
        );
        assert!(r.driver_script(5000).contains("\"timeout\":5000"));
    }

    #[test]
    fn parses_dialog_answers() {
        let r = Request::from_json(&json!({"url": "https://a.b", "on_dialog": "accept"})).unwrap();
        assert!(r.accept_dialogs);
        assert!(r.driver_script(5000).contains("\"acceptDialogs\":true"));
        assert!(r.output_flags().contains("acceptDialogs: true"));
        let r = Request::from_json(&json!({"url": "https://a.b", "on_dialog": "dismiss"})).unwrap();
        assert!(!r.accept_dialogs);
    }

    #[test]
    fn parses_kept_pages_and_options() {
        let r = Request::from_json(&json!({"url": "https://dpm.lol/", "keep": "dpm", "keep_ms": 120000, "block": ["image", "font"], "block_ads": false, "on_bot_check": "show", "request_id": "job-1"})).unwrap();
        assert_eq!(r.keep.as_deref(), Some("dpm"));
        assert_eq!(r.keep_ms, Some(120_000));
        assert!(r.rules.images && r.rules.fonts && !r.rules.media);
        assert_eq!(r.rules.ads, Some(false));
        assert!(r.show_bot_check);
        assert!(!r.accept_dialogs);
        assert_eq!(r.request_id.as_deref(), Some("job-1"));

        let r = Request::from_json(&json!({"page": "dpm", "script": "1"})).unwrap();
        assert!(r.url.is_none() && r.page.as_deref() == Some("dpm"));
        // Exactly one of url and page; keep only with url; plain names.
        assert!(Request::from_json(&json!({"page": "dpm", "url": "https://a.b"})).is_err());
        assert!(Request::from_json(&json!({"page": "dpm", "keep": "x"})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "keep": "a b"})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "block": ["script"]})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "on_bot_check": "x"})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "on_dialog": "x"})).is_err());
    }

    #[test]
    fn maps_codes_to_statuses() {
        assert_eq!(http_status(&json!({"ok": true})), 200);
        assert_eq!(http_status(&error("script", "x")), 200);
        assert_eq!(http_status(&error("bot_check", "x")), 200);
        assert_eq!(http_status(&error("timeout", "x")), 504);
        assert_eq!(http_status(&error("busy", "x")), 503);
        assert_eq!(http_status(&error("no_page", "x")), 404);
        assert!(keeps_page(&json!({"ok": true})) && keeps_page(&error("script", "x")));
        assert!(!keeps_page(&error("navigation", "x")) && !keeps_page(&error("timeout", "x")));
    }

    #[test]
    fn slots_wait_until_the_deadline() {
        let slots = Arc::new(Semaphore::new(1));
        let soon = || Instant::now() + Duration::from_millis(50);
        let never = || false;
        let first = slots.acquire(soon(), &never).expect("a free slot");
        let started = Instant::now();
        assert_eq!(
            slots.acquire(soon(), &never).err(),
            Some(Waited::Timeout),
            "full until the deadline"
        );
        assert!(started.elapsed() >= Duration::from_millis(40));
        drop(first);
        assert!(slots.acquire(soon(), &never).is_ok());
    }

    #[test]
    fn canceling_stops_a_queued_request() {
        let slots = Arc::new(Semaphore::new(1));
        let _held = slots.acquire(Instant::now(), &|| false).unwrap();
        let pending = Arc::new(Pending::default());
        let waiter = {
            let (slots, pending) = (Arc::clone(&slots), Arc::clone(&pending));
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                slots.acquire(deadline, &|| pending.is_canceled()).err()
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        let started = Instant::now();
        pending.cancel();
        assert_eq!(waiter.join().unwrap(), Some(Waited::Canceled));
        assert!(started.elapsed() < Duration::from_secs(1));
        let (job, _rx) = new_job(
            1,
            Request::from_json(&json!({"url": "https://a.b"})).unwrap(),
            1000,
        );
        assert!(!pending.start(&job), "a canceled request doesn't start");
    }

    #[test]
    fn decodes_queries() {
        let q = parse_query(
            "url=https%3A%2F%2Fa.b%2F%3Fx%3D1&script=document.title&html&block=image,font",
        );
        assert_eq!(q["url"], "https://a.b/?x=1");
        let v = query_to_json(&q);
        assert_eq!(v["html"], json!(true));
        assert_eq!(v["block"], json!(["image", "font"]));
        assert_eq!(percent_decode("a+b%2"), Some("a b%2".into()));
    }

    #[test]
    fn tokens_look_random() {
        let (a, b) = (new_token(), new_token());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
        assert!(constant_time_eq(&a, &a.clone()) && !constant_time_eq(&a, &b));
    }
}
