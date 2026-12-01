//! A local HTTP API for scripts: open a page out of sight, let its
//! JavaScript render, run a script in it and get the result back as JSON.
//!
//! The server listens on 127.0.0.1 only and every request needs the token
//! from `api-token.txt` in the RBz settings folder. It runs on its own
//! thread; the pages live on the UI thread (webviews are not `Send`), so the
//! two talk through [`Call`] messages. A page is created per request, shares
//! the browser's profile and WebView2 processes, and is destroyed as soon as
//! its result is sent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use iced::futures::{Stream, StreamExt};
use serde_json::{Value, json};

pub const DEFAULT_PORT: u16 = 9223;
/// Pages loading at the same time; more requests wait their turn, so a
/// script that fires many requests can't fill the memory.
const MAX_PAGES: usize = 4;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const MAX_TIMEOUT_MS: u64 = 300_000;

/// A message between the API thread and the UI thread.
#[derive(Debug, Clone)]
pub enum Call {
    /// Open a page for this job.
    Open(Arc<Job>),
    /// A page's script reported something (JSON text).
    Page(u64, String),
    /// Give up on a job: its page is destroyed.
    Close(u64),
    /// Quit the app (headless mode only).
    Quit,
}

/// One scrape request.
#[derive(Debug)]
pub struct Job {
    pub id: u64,
    pub request: Request,
    reply: Mutex<Option<mpsc::Sender<Value>>>,
}

impl Job {
    /// Sends the answer for this job. Only the first answer counts.
    pub fn answer(&self, value: Value) {
        if let Some(tx) = self.reply.lock().ok().and_then(|mut r| r.take()) {
            let _ = tx.send(value);
        }
    }
}

/// What a script asks for. See the README for the meaning of each field.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub url: String,
    pub script: Option<String>,
    pub wait_until: WaitUntil,
    pub wait_for: Option<String>,
    pub wait_ms: u64,
    pub timeout_ms: u64,
    pub html: bool,
    pub text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    DomContentLoaded,
    Load,
    NetworkIdle,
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
        let url = str_field("url").ok_or("\"url\" is required")?;
        if !(url.starts_with("http://") || url.starts_with("https://")) {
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
        Ok(Self {
            url,
            script: str_field("script"),
            wait_until,
            wait_for: str_field("wait_for"),
            wait_ms: num("wait_ms").unwrap_or(0).min(MAX_TIMEOUT_MS),
            timeout_ms: num("timeout_ms")
                .unwrap_or(DEFAULT_TIMEOUT_MS)
                .clamp(1_000, MAX_TIMEOUT_MS),
            html: flag("html"),
            text: flag("text"),
        })
    }

    /// The script that drives the page: it runs at the start of every
    /// document the page loads, waits as asked, then says it is ready.
    pub fn driver_script(&self) -> String {
        let config = json!({
            "waitUntil": match self.wait_until {
                WaitUntil::DomContentLoaded => "domcontentloaded",
                WaitUntil::Load => "load",
                WaitUntil::NetworkIdle => "networkidle",
            },
            "waitFor": self.wait_for,
            "waitMs": self.wait_ms,
            "timeout": self.timeout_ms,
            "html": self.html,
            "text": self.text,
        });
        DRIVER_SCRIPT.replace("__CONFIG__", &config.to_string())
    }
}

/// Runs inside the page before any of its own scripts.
const DRIVER_SCRIPT: &str = r#"
(function () {
  if (window.top !== window) return;
  var cfg = __CONFIG__;
  function post(msg) { window.ipc.postMessage('rbz-api:' + JSON.stringify(msg)); }
  // The page is out of sight; make it behave as if it were in front, and
  // never block on a dialog.
  try {
    Object.defineProperty(Document.prototype, 'hidden', { get: function () { return false; }, configurable: true });
    Object.defineProperty(Document.prototype, 'visibilityState', { get: function () { return 'visible'; }, configurable: true });
  } catch (e) {}
  window.alert = function () {};
  window.confirm = function () { return true; };
  window.prompt = function () { return null; };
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

  function sleep(ms) { return new Promise(function (r) { setTimeout(r, ms); }); }
  function waitFor(selector, ms) {
    var end = Date.now() + (ms || cfg.timeout);
    return new Promise(function (resolve, reject) {
      (function poll() {
        var el = document.querySelector(selector);
        if (el) return resolve(el);
        if (Date.now() > end) return reject(new Error('timed out waiting for ' + selector));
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
  function page(msg) {
    msg.url = location.href;
    msg.title = document.title;
    if (cfg.html) msg.html = document.documentElement ? document.documentElement.outerHTML : '';
    if (cfg.text) msg.text = document.body ? document.body.innerText : '';
    return msg;
  }

  var finished = false;
  window.rbz = {
    sleep: sleep,
    waitFor: waitFor,
    idle: idle,
    // Called by the user's script, which RBz injects once the page is ready.
    __start: function (id) { window.rbz.__started = id; },
    __finish: function (promise) {
      Promise.resolve(promise).then(function (v) {
        if (finished) return;
        finished = true;
        post(page({ t: 'done', ok: true, result: toJson(v) }));
      }, function (e) {
        if (finished) return;
        finished = true;
        post(page({ t: 'done', ok: false, error: String((e && e.message) || e) }));
      });
    },
  };

  // Cloudflare-style bot checks show an interstitial and then load the real
  // page by themselves; wait for that instead of scraping the check.
  function botCheckPassed() {
    var end = Date.now() + Math.max(500, cfg.timeout - 1000);
    return new Promise(function (resolve, reject) {
      (function poll() {
        if (!/^(just a moment|checking your browser|attention required)/i.test(document.title)) return resolve();
        if (Date.now() > end) return reject(new Error('stuck on the site\'s bot check; open the site once in RBz and pass it there, then try again'));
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
      finished = true;
      post(page({ t: 'done', ok: false, error: String((e && e.message) || e) }));
    });
})();
"#;

/// The user's script, wrapped so its result (or error) comes back. `as_body`
/// false treats the script as an expression (`document.title`), true as a
/// function body (`const x = ...; return x`). A wrapper that doesn't parse
/// never calls `__start`, which [`probe_script`] notices.
pub fn user_script(script: &str, attempt: u32, as_body: bool) -> String {
    let inner = if as_body {
        format!("(async function () {{\n{script}\n}}).call(window)")
    } else {
        format!("(async function () {{ return (\n{script}\n); }}).call(window)")
    };
    format!("window.rbz.__start({attempt}); window.rbz.__finish({inner});")
}

/// Runs right after [`user_script`]: tells RBz if that script failed to parse.
pub fn probe_script(attempt: u32) -> String {
    format!(
        "if (!window.rbz || window.rbz.__started !== {attempt}) \
         window.ipc.postMessage('rbz-api:' + JSON.stringify({{ t: 'unparsed', attempt: {attempt} }}));"
    )
}

/// Runs when there is no script: reports the page as it is.
pub const NO_SCRIPT: &str = "window.rbz.__finish(null);";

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
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Turns the API on or off. The server thread starts the first time it is
/// turned on and then stays, answering 503 while off.
pub fn set_enabled(on: bool, headless: bool) {
    ENABLED.store(on, Ordering::SeqCst);
    HEADLESS.store(headless, Ordering::SeqCst);
    if on {
        static STARTED: OnceLock<()> = OnceLock::new();
        STARTED.get_or_init(|| {
            std::thread::spawn(serve);
        });
    }
}

/// The port to listen on: `--api-port N`, then RBZ_API_PORT, then 9223.
pub fn port() -> u16 {
    let mut args = std::env::args();
    while let Some(arg) = args.next() {
        if arg == "--api-port"
            && let Some(port) = args.next().and_then(|p| p.parse().ok())
        {
            return port;
        }
    }
    std::env::var("RBZ_API_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PORT)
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

fn serve() {
    let port = port();
    let server = match tiny_http::Server::http(("127.0.0.1", port)) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("rbz: API could not listen on 127.0.0.1:{port}: {err}");
            if HEADLESS.load(Ordering::SeqCst) {
                // Another RBz already serves the API; nothing for us to do.
                send(Call::Quit);
            }
            return;
        }
    };
    let token = token();
    eprintln!("rbz: API listening on http://127.0.0.1:{port}");
    for request in server.incoming_requests() {
        let token = token.clone();
        std::thread::spawn(move || handle(request, &token));
    }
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

fn handle(mut request: tiny_http::Request, token: &str) {
    if !ENABLED.load(Ordering::SeqCst) {
        return respond(
            request,
            503,
            json!({"ok": false, "error": "the API is turned off"}),
        );
    }
    // Web pages may not call the API: a browser always sends Origin on
    // cross-site requests, and a Host other than localhost means a DNS
    // rebinding attempt.
    if header(&request, "Origin").is_some() {
        return respond(
            request,
            403,
            json!({"ok": false, "error": "requests from web pages are not allowed"}),
        );
    }
    let host_ok = header(&request, "Host").is_none_or(|h| {
        let name = h.rsplit_once(':').map_or(h, |(name, _)| name);
        matches!(name, "127.0.0.1" | "localhost" | "[::1]")
    });
    if !host_ok {
        return respond(
            request,
            403,
            json!({"ok": false, "error": "bad Host header"}),
        );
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
            json!({"ok": true, "name": "rbz", "version": env!("CARGO_PKG_VERSION")}),
        );
    }
    if !given.is_some_and(|g| constant_time_eq(g.trim(), token)) {
        return respond(
            request,
            401,
            json!({"ok": false, "error": "missing or wrong token (see api-token.txt in the RBz settings folder)"}),
        );
    }

    let method = request.method().clone();
    match (method, path.as_str()) {
        (tiny_http::Method::Post, "/shutdown") => {
            if HEADLESS.load(Ordering::SeqCst) {
                respond(request, 200, json!({"ok": true}));
                send(Call::Quit);
            } else {
                respond(
                    request,
                    403,
                    json!({"ok": false, "error": "only a headless RBz can be shut down"}),
                );
            }
        }
        (method @ (tiny_http::Method::Get | tiny_http::Method::Post), "/scrape") => {
            let body = if method == tiny_http::Method::Post {
                let mut text = String::new();
                if request.as_reader().read_to_string(&mut text).is_err() {
                    return respond(
                        request,
                        400,
                        json!({"ok": false, "error": "could not read the body"}),
                    );
                }
                match serde_json::from_str::<Value>(&text) {
                    Ok(value) => value,
                    Err(err) => {
                        return respond(
                            request,
                            400,
                            json!({"ok": false, "error": format!("body is not JSON: {err}")}),
                        );
                    }
                }
            } else {
                query_to_json(&query)
            };
            match Request::from_json(&body) {
                Ok(job) => {
                    let (status, value) = run(job);
                    respond(request, status, value);
                }
                Err(err) => respond(request, 400, json!({"ok": false, "error": err})),
            }
        }
        _ => respond(
            request,
            404,
            json!({"ok": false, "error": "unknown endpoint (use POST /scrape)"}),
        ),
    }
}

/// Runs one job on the UI thread and waits for its answer.
fn run(request: Request) -> (u16, Value) {
    let _slot = Slot::take();
    let started = Instant::now();
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let timeout = Duration::from_millis(request.timeout_ms);
    let (tx, rx) = mpsc::channel();
    send(Call::Open(Arc::new(Job {
        id,
        request,
        reply: Mutex::new(Some(tx)),
    })));
    let mut value = match rx.recv_timeout(timeout) {
        Ok(value) => value,
        Err(_) => {
            send(Call::Close(id));
            json!({"ok": false, "error": format!("timed out after {} ms", timeout.as_millis())})
        }
    };
    let status = if value.get("ok") == Some(&Value::Bool(true)) {
        200
    } else if value
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|e| e.starts_with("timed out"))
    {
        504
    } else {
        // The page answered, but the script failed; still a valid answer.
        200
    };
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "elapsed_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
    }
    (status, value)
}

/// One of the [`MAX_PAGES`] places for a page; waits while all are taken.
struct Slot;

fn slots() -> &'static (Mutex<usize>, Condvar) {
    static SLOTS: OnceLock<(Mutex<usize>, Condvar)> = OnceLock::new();
    SLOTS.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

impl Slot {
    fn take() -> Self {
        let (lock, cvar) = slots();
        let mut used = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= MAX_PAGES {
            used = cvar.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let (lock, cvar) = slots();
        let mut used = lock.lock().unwrap_or_else(|e| e.into_inner());
        *used -= 1;
        cvar.notify_one();
    }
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
            "wait_ms" | "timeout_ms" => {
                value.parse::<u64>().map(Value::from).unwrap_or(Value::Null)
            }
            "html" | "text" => Value::Bool(matches!(value.as_str(), "1" | "true" | "yes" | "")),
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
        assert!(Request::from_json(&json!({})).is_err());
        assert!(Request::from_json(&json!({"url": "file:///c:/x"})).is_err());
        assert!(Request::from_json(&json!({"url": "https://a.b", "wait_until": "soon"})).is_err());
        assert!(r.driver_script().contains("\"waitUntil\":\"networkidle\""));
    }

    #[test]
    fn decodes_queries() {
        let q = parse_query("url=https%3A%2F%2Fa.b%2F%3Fx%3D1&script=document.title&html");
        assert_eq!(q["url"], "https://a.b/?x=1");
        let v = query_to_json(&q);
        assert_eq!(v["html"], json!(true));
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
