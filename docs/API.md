# RBz scraping API

RBz can load web pages for your scripts. You send it a URL and some JavaScript. RBz opens the page out of sight, waits for the site's own JavaScript to render, runs your JavaScript in the page and sends the result back as JSON.

Because it uses a real browser engine (WebView2 on Windows), it works on sites that build their pages with JavaScript, like dpm.lol, op.gg, u.gg or leagueoflegends.com, where a plain HTTP request only gets an empty shell.

- [Quick start](#quick-start)
- [Turning the API on](#turning-the-api-on)
- [The token](#the-token)
- [Endpoints](#endpoints)
- [Request fields](#request-fields)
- [The answer](#the-answer)
- [Writing the script](#writing-the-script)
- [Waiting for the page](#waiting-for-the-page)
- [Kept pages](#kept-pages)
- [Error codes](#error-codes)
- [Examples](#examples)
- [Cloudflare and other bot checks](#cloudflare-and-other-bot-checks)
- [Running RBz from another program](#running-rbz-from-another-program)
- [Running it on another PC](#running-it-on-another-pc)
- [Linux](#linux)
- [Limits and memory](#limits-and-memory)
- [Troubleshooting](#troubleshooting)

## Quick start

1. Start RBz without a window: `rbz.exe --headless`. (Or open RBz normally and turn on Settings › **Local API**.)
2. Get the token: it is in `%APPDATA%\RBz\api-token.txt`, or use Settings › **Copy API token**.
3. Ask for a page, in PowerShell:

```powershell
$token = Get-Content "$env:APPDATA\RBz\api-token.txt"
$body = @{ url = "https://www.leagueoflegends.com/en-us/champions/"; wait_until = "networkidle"; script = "document.title" } | ConvertTo-Json
Invoke-RestMethod -Method Post http://127.0.0.1:9223/scrape -Headers @{ Authorization = "Bearer $token" } -Body $body -ContentType "application/json"
```

```text
ok         : True
result     : Champions
url        : https://www.leagueoflegends.com/en-us/champions/
title      : Champions
elapsed_ms : 2088
```

## Turning the API on

The API is off unless you turn it on, in one of two ways:

| | How | When to use it |
| --- | --- | --- |
| **In the browser** | Settings › "Local API" switch. Takes effect at once and is remembered. | You have RBz open anyway and want your scripts to use it. |
| **Headless** | Run `rbz.exe --headless` | Scripts only. No window, no tabs, nothing on the taskbar. Stop it with `POST /shutdown` (or Task Manager). |

Other start options:

| Option | Environment variable | Meaning |
| --- | --- | --- |
| `--api` | | Opens the normal browser with the API on for that run, without changing the setting. |
| `--api-port N` | `RBZ_API_PORT` | Listen on port N instead of **9223**. `0` picks any free port; the [ready line](#running-rbz-from-another-program) says which. |
| `--data-dir PATH` | `RBZ_DATA_DIR` | Keep everything (settings, token, history, cookies and the browser profile, the ad-block list cache) in this folder instead of `%APPDATA%\RBz` and `%LOCALAPPDATA%\RBz`. The folder is made if needed. |
| `--max-pages N` | `RBZ_MAX_PAGES` | Pages open at once (1 to 16, default 4). |
| `--parent-pid PID` | | Quit when that process ends. |
| `--lang LIST` | `RBZ_LANG` | The languages pages are told the browser prefers, in order, such as `et,en`. Sent as `Accept-Language` and shown in `navigator.languages`. Without it, the engine's default applies (on Linux, only `en-US`). On Windows only the first language is used, and WebKitGTK shows only the first in `navigator.languages`. |
| `--user-agent TEXT` | `RBZ_USER_AGENT` | Replaces the engine's user agent string for every page. |
| | `RBZ_API_TOKEN` | Use this token instead of the one in `api-token.txt`. |

Options take `--name value` or `--name=value`. Web addresses given after the options (`rbz https://example.com`) open as tabs in the normal browser, and the last one is selected. A tab that is already open at that address is selected instead of opening it again.

Only one RBz can serve the API on a port. A headless RBz that can't get its port **fails loudly**: it prints an error line, and exits with code 2 (see [Running RBz from another program](#running-rbz-from-another-program)), so a program never ends up talking to some other RBz by mistake. The normal browser window just logs it and runs without the API.

The headless copy uses the same profile as the browser (unless you give it `--data-dir`), so it has your cookies and sign-ins. It never changes your saved tabs.

## The token

Every request (except `/health`) must carry the token, so other programs on your PC can't use your browser behind your back.

- RBz makes the token the first time the API starts and saves it in `%APPDATA%\RBz\api-token.txt`. Settings › **Copy API token** copies it.
- To pick your own, start RBz with the environment variable `RBZ_API_TOKEN` set. It wins over the file.
- To make a new one, delete `api-token.txt` and restart RBz.

Send it in any one of these ways:

| Way | Example |
| --- | --- |
| Header (recommended) | `Authorization: Bearer 3f9c…` |
| Header | `X-RBz-Token: 3f9c…` |
| Query string | `?token=3f9c…` |

Programs should always use the `Authorization: Bearer` header. The query string form is only for quick tests in a browser address bar: it puts the token in the URL, where it can end up in logs and shell history.

The API only listens on `127.0.0.1`, so it can't be reached from other computers. It also refuses requests from web pages (anything with an `Origin` header), so a website you visit can't call it either.

## Endpoints

| Method and path | What it does |
| --- | --- |
| `GET /health` | Says whether the API is up: `{"ok": true, "name": "rbz", "version": "0.1.0", "ready": true, "headless": true, "max_pages": 4}`. `ready` turns true once pages can be opened. No token needed. |
| `POST /scrape` | Loads a page and runs your script, or runs a script in a [kept page](#kept-pages). Takes a JSON body ([fields below](#request-fields)). |
| `GET /scrape?url=…&script=…` | The same, with the fields in the query string (URL-encoded; `block` as `image,font`). Handy for quick tests in a browser address bar or curl. |
| `POST /close` | Closes a kept page: `{"page": "dpm"}` → `{"ok": true, "closed": true}`. A request running in it ends with `code: "canceled"`. |
| `POST /cancel` | Ends a request: `{"request_id": "job-42"}` → `{"ok": true, "canceled": true}`. Works while the request still waits for a free page (or its turn in a kept page) and while it runs. It answers at once with `code: "canceled"`. A running request's page is closed (a kept one too); a queued one never gets a page. `canceled` is false when no request with that id is waiting or running. |
| `GET /pages` | Lists kept pages: `{"ok": true, "pages": [{"page": "dpm", "busy": false, "idle_ms": 5300, "keep_ms": 120000}]}`. |
| `POST /shutdown` | Quits a headless RBz. Refused (403) when the API is served by the normal browser window, so a script can't close your browser. |

## Request fields

Give either `url` (open a page) or `page` (use a kept page), not both.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `url` | string | | The page to open. Must start with `http://` or `https://`. |
| `page` | string | | Run the script in this [kept page](#kept-pages) instead, without loading anything. The wait fields below don't apply. |
| `keep` | string | | With `url`: keep the page open afterwards under this name. Names are 1-64 letters, digits, `-`, `_`, `.` or `:`. |
| `keep_ms` | number | `60000` | Close a kept page after this long without requests (1000 to 1800000). Sent with `page`, it changes the page's time. |
| `request_id` | string | | A name of your choosing, so you can stop the request with `POST /cancel`. Same rules as `keep`; two running requests can't share one. |
| `script` | string | none | JavaScript to run in the page once it is ready. See [Writing the script](#writing-the-script). Without a script, `result` is `null` (useful with `html` or `text`). |
| `wait_until` | string | `"load"` | When the page counts as loaded: `"domcontentloaded"` (HTML parsed), `"load"` (images and scripts loaded too), or `"networkidle"` (after load, no requests for half a second). |
| `wait_for` | string | none | A CSS selector. Waits until an element matching it exists before running the script. **The most reliable way to wait for data a page fetches with JavaScript.** |
| `wait_ms` | number | `0` | Extra milliseconds to wait after all the above. |
| `timeout_ms` | number | `30000` | Give up after this long (1000 to 300000). |
| `html` | bool | `false` | Add the page's full HTML (`document.documentElement.outerHTML`) to the answer. |
| `text` | bool | `false` | Add the page's visible text (`document.body.innerText`) to the answer. |
| `block` | list | `[]` | Kinds of resources the page may not load: any of `"image"`, `"media"`, `"font"`, `"stylesheet"`. Pages load faster and use less memory. Scripts and fetches are never blocked (bot checks need them). Windows only; elsewhere it is ignored. |
| `block_ads` | bool | the setting | Block ads and trackers in this page, whatever Settings › "Block ads and trackers" says. Leave it out to follow the setting. Windows only. |
| `on_bot_check` | string | `"fail"` | `"show"`: when the page hits a bot check, show it in a window so someone at the PC can pass it, and keep waiting (up to `timeout_ms`). See [bot checks](#cloudflare-and-other-bot-checks). |
| `on_dialog` | string | `"dismiss"` | How `alert`, `confirm` and `prompt` are answered. `"dismiss"`: `confirm` returns false and `prompt` returns null. `"accept"`: `confirm` returns true and `prompt` returns its default text. Either way the page never waits, and the answer lists them in `dialogs`. |

The `timeout_ms` clock starts when RBz gets the request, so time spent waiting for a free page counts too. A request that can't get a page before its timeout ends with `code: "busy"`.

The waits happen in this order: `wait_until`, then any bot check clearing, then `wait_for`, then `wait_ms`, then your script.

## The answer

Always JSON:

```json
{
  "ok": true,
  "result": ["Aatrox", "Ahri", "Akali"],
  "url": "https://www.leagueoflegends.com/en-us/champions/",
  "title": "Champions",
  "status": 200,
  "html": "<html>…",
  "text": "…",
  "elapsed_ms": 2088
}
```

| Field | Meaning |
| --- | --- |
| `ok` | `true` if the page loaded and your script finished without throwing. |
| `result` | What your script returned, as JSON. |
| `code` | Only when `ok` is false: what kind of failure it was, for programs. See [Error codes](#error-codes). |
| `error` | Only when `ok` is false: what went wrong, for people, for example `"timed out waiting for .stats-table"`, `"the script has a syntax error"`, or the message your script threw. The wording may change; match on `code` instead. |
| `url` | Where the page ended up, after redirects. |
| `title` | The page's title. |
| `status` | The HTTP status of the page's main document (200, 404, 500…), so you can tell a missing page from an empty one. A 404 page still loads and runs your script, so check it yourself. `null` when the engine doesn't say (a few cached or local pages). In a kept page, the status of its last load. |
| `html`, `text` | Only when you asked for them. Also sent when `ok` is false, which helps you see what the page showed. |
| `dialogs` | Only when the page showed any since the last answer: a list of `{"type": "alert" \| "confirm" \| "prompt", "message": "…", "accepted": true \| false}`, oldest first. |
| `elapsed_ms` | How long the whole request took. |

HTTP status codes:

| Status | When |
| --- | --- |
| 200 | The page answered. Check `ok`: a script that threw, a `wait_for` that never matched, a bot check or a page that failed to load are all a 200 with `ok: false` and a `code`. |
| 400 | The request is wrong (`bad_request`): no `url`, a body that isn't JSON, an unknown `wait_until`. |
| 401 | Missing or wrong token (`unauthorized`). |
| 403 | A request from a web page, or `/shutdown` on the normal browser (`forbidden`). |
| 404 | No kept page with that name (`no_page`), or an unknown path (`not_found`). |
| 409 | The request was canceled (`canceled`). |
| 500 | RBz couldn't open a page at all (`internal`). |
| 503 | No free page before the timeout (`busy`), or the API was turned off in Settings (`disabled`). |
| 504 | The whole request ran past `timeout_ms` (`timeout`). |

## Writing the script

The script runs inside the page, like code typed into the browser's console.

**An expression or a function body: both work.** RBz tries the script as an expression first, then as the body of a function:

```js
document.title
```

```js
const rows = document.querySelectorAll("table tr");
return [...rows].map(r => [...r.cells].map(c => c.innerText.trim()));
```

**`await` works**, so you can wait inside the script too:

```js
await rbz.waitFor(".match-history", 10000);
return document.querySelectorAll(".match").length;
```

**Helpers** RBz adds to every page:

| Helper | Does |
| --- | --- |
| `await rbz.waitFor(selector, ms)` | Waits for an element and returns it. Throws if it doesn't appear within `ms` (default: the request's `timeout_ms`). |
| `await rbz.sleep(ms)` | Waits `ms` milliseconds. |
| `await rbz.idle(ms)` | Waits until no requests have been made for `ms` milliseconds (default 500). |

**What comes back:**

- Plain values, arrays and objects come back as JSON.
- An element comes back as its HTML (`outerHTML`).
- A list of elements (`querySelectorAll`) comes back as an array of their HTML.
- `undefined` comes back as `null`.
- Anything that can't be turned into JSON comes back as a string.

So usually it is best to pick out exactly what you need in the script and return plain data, rather than HTML you then have to parse again.

**Finding the right selectors.** Open the site in Chrome or Edge, right-click the number you want › **Inspect**, and look at the element's tag and classes. Prefer stable things like `id`, `data-*` attributes or table structure over long generated class names (`css-1x2y3z`), which change whenever the site is rebuilt.

**Dialogs and pop-ups** can't get in the way: `alert`, `confirm` and `prompt` never wait in API pages. They are answered as `on_dialog` says (dismissed unless you send `"accept"`) and listed in the answer's `dialogs`. Links that open new windows are ignored. The page also believes it is visible on screen, so sites that pause when hidden keep working.

## Waiting for the page

Most mistakes in scraping come from reading the page too early. Pick the wait that fits the site:

| Situation | Use |
| --- | --- |
| The data is in the HTML from the start | Nothing extra (`wait_until: "load"`, the default) |
| The site fetches data with JavaScript and you know what element it adds | `wait_for: ".the-element"` (best) |
| You don't know a selector, the page just needs to settle | `wait_until: "networkidle"` |
| The content appears after an animation or timer | `wait_ms: 1500` on top of the above |
| You need several steps (click a tab, then wait) | Do it in the script with `await rbz.waitFor(...)` |

`networkidle` can finish early on a page that waits a while before fetching, so `wait_for` is the safer choice when you can.

## Kept pages

Normally every request opens a fresh page and closes it afterwards, so each one pays a full page load (and any bot check) again. When you need several things from one site, keep one page open and run scripts in it:

```jsonc
// 1. Open the page and keep it, under a name of your choosing.
POST /scrape  {"url": "https://dpm.lol/", "keep": "dpm", "keep_ms": 120000, "script": "document.title"}

// 2. Run more scripts in it. No "url": nothing loads, the script runs at once.
POST /scrape  {"page": "dpm", "script": "const r = await fetch('/v1/search?gameName=Faker'); return r.json()"}
POST /scrape  {"page": "dpm", "script": "return Promise.all(paths.map(p => fetch(p).then(r => r.text())))"}

// 3. Close it when done (or let it expire after keep_ms without requests).
POST /close   {"page": "dpm"}
```

Same-origin `fetch()` calls from a kept page carry the site's cookies (including a passed bot check), which makes "one page load plus many fetches" the fastest way to read a site that has a JSON API of its own.

How kept pages behave:

- A page is only kept when it loaded: the first request answered `ok: true`, or only its script failed (`code: "script"`). Otherwise there is nothing to keep and a later `"page"` request gets `no_page`.
- A kept page runs **one request at a time**. Others for the same page queue up, each within its own `timeout_ms`, and get `busy` if their turn doesn't come in time.
- A kept page counts as one of the open pages (see `--max-pages`) until it closes.
- It closes after `keep_ms` with no requests (default one minute), on `POST /close`, when a request in it times out or is canceled while running (the script may still be stuck), or when another request keeps a new page under the same name.
- If the page navigates while a script runs (it reloads, or the site shows its bot check again), the script's result is lost: the request ends with `code: "navigation"` and the page is closed. Open it again with `url` and `keep`.
- If the page navigates by itself between requests, later scripts run in the new document.
- `html`, `text`, `block` and `block_ads` apply per request, also in a kept page.
- When a kept page is gone, requests for it answer 404 with `code: "no_page"`: open it again with `url` and `keep`.

## Error codes

Every error answer has a `code` next to `error`. Programs should match on `code`, not on the text.

| `code` | HTTP | Meaning | Usually |
| --- | --- | --- | --- |
| `bot_check` | 200 | The page stayed on a "Just a moment…" style check until the timeout. | Someone has to pass the check (see [bot checks](#cloudflare-and-other-bot-checks)). |
| `wait_for` | 200 | The `wait_for` selector (or `rbz.waitFor` in your script) never matched. | The site's layout changed, or the data didn't load. |
| `script` | 200 | Your script threw, or has a syntax error. `error` has the message. | A bug in the script, or the page differs from what it expects. |
| `navigation` | 200 | The page didn't load (DNS, TLS, refused or reset connections, or an HTTP error with no page), or it navigated away while the script ran. | Retry later. |
| `timeout` | 504 | The request ran past `timeout_ms`. | Retry later, or raise `timeout_ms`. |
| `busy` | 503 | No free page (or no turn in a kept page) before the timeout. | Retry later, or send fewer requests at once. |
| `canceled` | 409 | Stopped by `POST /cancel` or `POST /close`. | |
| `no_page` | 404 | No kept page with that name. | Open it again with `url` and `keep`. |
| `bad_request` | 400 | The request itself is wrong. | Fix the request. |
| `unauthorized` | 401 | Missing or wrong token. | |
| `forbidden` | 403 | From a web page, or `/shutdown` on the normal browser. | |
| `disabled` | 503 | The API is turned off in Settings. | |
| `not_found` | 404 | Unknown endpoint. | |
| `internal` | 500 | RBz couldn't create a page. | Retry; if it keeps happening, restart RBz. |

## Examples

### curl (Git Bash, WSL, or curl.exe in PowerShell)

```sh
TOKEN=$(cat "$APPDATA/RBz/api-token.txt")

curl -s -X POST http://127.0.0.1:9223/scrape \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"url": "https://example.com/", "script": "document.querySelector(\"p\").innerText"}'
```

Quick test with `GET` (everything URL-encoded):

```sh
curl "http://127.0.0.1:9223/scrape?token=$TOKEN&url=https%3A%2F%2Fexample.com%2F&text=true"
```

### PowerShell

```powershell
$token = Get-Content "$env:APPDATA\RBz\api-token.txt"
$body = @{
  url        = "https://www.leagueoflegends.com/en-us/champions/"
  wait_until = "networkidle"
  script     = @'
const names = [...document.querySelectorAll('a[href*="/champions/"]')]
  .map(a => a.innerText.trim()).filter(Boolean);
return [...new Set(names)];
'@
} | ConvertTo-Json
$r = Invoke-RestMethod -Method Post http://127.0.0.1:9223/scrape `
  -Headers @{ Authorization = "Bearer $token" } -Body $body -ContentType "application/json"
"$($r.result.Count) champions"
```

### Python

A ready-made script is in [`examples/scrape.py`](../examples/scrape.py). It needs only the standard library and starts a headless RBz if none is running. The core of it:

```python
import json, os, pathlib, urllib.request

API = "http://127.0.0.1:9223"
TOKEN = (pathlib.Path(os.environ["APPDATA"]) / "RBz" / "api-token.txt").read_text().strip()

def scrape(url, script=None, **options):
    body = json.dumps(dict(url=url, script=script, **options)).encode()
    request = urllib.request.Request(API + "/scrape", data=body, headers={
        "Authorization": "Bearer " + TOKEN, "Content-Type": "application/json"})
    with urllib.request.urlopen(request, timeout=options.get("timeout_ms", 30000) / 1000 + 10) as r:
        answer = json.load(r)
    if not answer["ok"]:
        raise RuntimeError(answer["error"])
    return answer["result"]
```

Set `RBZ_EXE` at the top of `examples/scrape.py` to where your `rbz.exe` is, so it can start it for you.

### League of Legends: all champion names

Tested working (the champions page is built with JavaScript):

```python
champions = scrape(
    "https://www.leagueoflegends.com/en-us/champions/",
    wait_until="networkidle",
    script="""
        const names = [...document.querySelectorAll('a[href*="/champions/"]')]
            .map(a => a.innerText.trim()).filter(Boolean);
        return [...new Set(names)];
    """,
)
print(len(champions), champions[:5])
```

### League stats sites: a table into rows

Stats sites (dpm.lol, op.gg, u.gg, …) change their layout often, so treat the selectors below as a starting point and check them with Inspect. This pattern reads any HTML table into a list of dictionaries:

```python
rows = scrape(
    "https://dpm.lol/",                 # the page with the table you want
    wait_for="table",                    # or a more exact selector, e.g. "table.leaderboard"
    timeout_ms=45000,
    script="""
        const table = document.querySelector('table');
        const head = [...table.querySelectorAll('thead th')].map(th => th.innerText.trim());
        return [...table.querySelectorAll('tbody tr')].map(tr => {
            const cells = [...tr.cells].map(td => td.innerText.trim());
            return Object.fromEntries(cells.map((c, i) => [head[i] || ('col' + i), c]));
        });
    """,
)
for row in rows[:10]:
    print(row)
```

If a site isn't built from a `<table>`, return the pieces you need directly:

```js
return [...document.querySelectorAll('.player-row')].map(row => ({
  name: row.querySelector('.name')?.innerText.trim(),
  rank: row.querySelector('.rank')?.innerText.trim(),
  winrate: parseFloat(row.querySelector('.winrate')?.innerText),
}));
```

**Tip:** many of these sites load their numbers from a JSON API of their own. Run a page once with a script that lists what it fetched, and you may find a cleaner data source to read directly:

```js
await rbz.idle(1000);
return performance.getEntriesByType('resource')
  .filter(e => ['fetch', 'xmlhttprequest'].includes(e.initiatorType))
  .map(e => e.name);
```

### Many pages

Send requests one after another, or up to four at a time; RBz runs at most four pages at once and queues the rest:

```python
from concurrent.futures import ThreadPoolExecutor

urls = [f"https://example.com/page/{n}" for n in range(1, 11)]
with ThreadPoolExecutor(max_workers=4) as pool:
    titles = list(pool.map(lambda u: scrape(u, "document.title"), urls))
```

Be kind to the sites: a short pause between requests (`time.sleep(1)`) lowers the chance of being rate-limited or shown a bot check.

## Cloudflare and other bot checks

Some sites, dpm.lol among them, sometimes show a "Just a moment…" / "Performing security verification" page first. RBz handles it like this:

1. If the check passes by itself (it usually does for a normal home PC), RBz waits for the real page and carries on. Nothing for you to do.
2. If it needs a click or never passes, the request ends with `ok: false` and `code: "bot_check"`.

To fix the second case, either:

- **Open the site once in the normal RBz window and pass the check there.** The API uses the same profile, so the cookie that proves you passed (it lasts for days to weeks) is used by your scripts too. When it runs out, do it again. (With `--data-dir`, use a normal RBz started with the same `--data-dir`.)
- **Or send `"on_bot_check": "show"`.** When the page hits the check, RBz shows it: a headless RBz opens its window with the page in it, and the normal browser shows it over its own window. Someone at the PC clicks the check; once the real page loads, the window hides again and the request carries on. It still ends with `bot_check` if nobody passes it before `timeout_ms`, so give it a long timeout (up to 300000). A headless RBz can only show the window on Windows.

Once passed, keep the page with `keep` so later requests don't meet the check again.

Bot checks are stricter for cloud servers and VPNs. On GitHub's test machines dpm.lol never let the API through, while ordinary sites worked.

## Running RBz from another program

A program can ship `rbz.exe` next to itself and run it as a private, headless child process. Start it like this:

```text
rbz.exe --headless --data-dir <your work dir>\rbz --api-port 0 --parent-pid <your pid>
```

with the environment variable `RBZ_API_TOKEN` set to a random value you make for each start.

- **`--data-dir`** keeps the bundled copy's profile, cookies, settings and token in your folder. It never touches a personal RBz install on the same PC, and that one never sees it.
- **`--api-port 0`** picks a free port, so two programs (or a personal RBz on 9223) never collide.
- **`--parent-pid`** makes RBz quit when your program exits or crashes. RBz checks for this continuously and quits within a second or so.
- **`RBZ_API_TOKEN`** means no token file needs reading, and a stale RBz from an earlier run can't answer your requests.

**The ready line.** RBz writes one JSON line to stdout when it can run jobs:

```json
{"event":"ready","port":53122,"version":"0.1.0","pid":4242,"data_dir":"C:\\work\\rbz"}
```

Wait for it, take `port` from it, then send requests. (`GET /health` also says `"ready": true` from then on, and its `version` lets you check for a minimum version.)

**Startup failures** also come as one JSON line on stdout, then RBz exits with a non-zero code:

| Exit code | Line | Meaning |
| --- | --- | --- |
| 2 | `{"event":"error","code":"port_in_use","error":"…"}` | The port is taken. Only happens with a fixed `--api-port`. |
| 1 | `{"event":"error","code":"no_display","error":"…"}` | Linux only: there is no X display. Run it under Xvfb (see [Linux](#linux)). |
| 1 | `{"event":"error","code":"platform","error":"…"}` | The window toolkit or web engine could not start. |
| 1 | `{"event":"error","code":"data_dir","error":"…"}` | The data folder couldn't be made. |

Everything else RBz logs goes to stderr. Read (or discard) stdout and stderr so the pipes never fill up.

**Stopping it:** `POST /shutdown`, or simply exit your program when you used `--parent-pid`.

**A smaller build.** The normal `rbz.exe` can import passwords, cookies and history from Chrome and Firefox (Settings › Import; never in headless mode). To ship a copy without that code, which is smaller and less likely to worry antivirus programs, build it with `cargo build --release -p rbz --no-default-features`. Everything else, the API included, is the same. Releases include this build as `rbz-<version>-windows-x64-api.exe`.

**Versions.** Tagged versions (`v0.1.0` and so on; made by pushing a tag or with Releases › Draft a new release on GitHub) are published on the repository's Releases page as `rbz-<version>-windows-x64.exe` and `.zip`, with a `SHA256SUMS.txt`, so you can pin and verify the exact build you bundle. `GET /health` returns the running `version`.

**Disconnects.** RBz can't tell when your HTTP client hangs up, so a request you abandon keeps its page until its `timeout_ms`. To stop one early, give it a `request_id` and call `POST /cancel`.

## Running it on another PC

To use the API on a friend's PC (or a second computer of yours):

1. Copy `rbz.exe` to that PC. It needs nothing else: Windows 10 and 11 already have the WebView2 runtime.
2. Copy your script (for example `scrape.py`) too, and install Python there if the script needs it.
3. Run `rbz.exe --headless` there, or let the script start it. That PC gets its own token in its own `%APPDATA%\RBz\api-token.txt`, which a script that reads the file picks up by itself.
4. If the sites show bot checks, open them once in RBz on that PC as well: cookies are per PC.

The script has to run on the same PC as RBz, because the API only accepts connections from the PC itself. This is deliberate, so nobody on the network can drive the browser. If you really need to reach it from another computer, use an SSH tunnel rather than opening it up, for example `ssh -L 9223:127.0.0.1:9223 friend-pc`.

## Linux

RBz also runs on Linux (WebKitGTK), but it needs an X11 display even with `--headless`, because the engine draws pages inside a window. On a machine without a desktop, run it under Xvfb:

```sh
sudo apt-get install xvfb libwebkit2gtk-4.1-0 libxkbcommon-x11-0
xvfb-run -a ./rbz --headless --data-dir ./rbz-data --api-port 0
```

Without a display, RBz exits with code 1 and the `no_display` error line instead of starting. RBz turns off WebKitGTK's DMA-BUF renderer, which needs a GPU and crashes the window under Xvfb; set `WEBKIT_DISABLE_DMABUF_RENDERER=0` to keep it.

On Linux the engine tells sites it prefers only `en-US` and uses WebKitGTK's own user agent, which names an old Safari version. Use `--lang` (for example `--lang et,en`) to send the languages your users would.

Differences from Windows: `block` and `block_ads` are ignored, `on_bot_check: "show"` can't show a window from a headless RBz, and there are no release builds for Linux yet. Everything else (kept pages, codes, `status`, the ready line) works the same.

## Limits and memory

- At most **4 pages** are open at once (change it with `--max-pages`; kept pages count). More requests wait their turn, up to their `timeout_ms`, rather than failing.
- Each page is destroyed as soon as its answer is sent, unless it is [kept](#kept-pages). Pages share the browser's WebView2 processes and are counted in its process limit, so a running scrape adds roughly one page's worth of memory. In headless mode, all WebView2 processes exit shortly after the last job.
- Ads and trackers are blocked in API pages too (when "Block ads and trackers" is on), which makes pages load faster.
- `timeout_ms` is at most 5 minutes per request.
- Pages scraped through the API do not appear in your history and don't change your tabs.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| `Connection refused` | The API isn't running: start `rbz.exe --headless` or turn on Settings › Local API. Check the port if you changed it. |
| `401 missing or wrong token` | Read the token again from `%APPDATA%\RBz\api-token.txt` (or `api-token.txt` in your `--data-dir`); it changes if the file was deleted. Make sure there's no extra space or newline. |
| `503 the API is turned off` | Turn Settings › Local API back on. |
| `timed out waiting for …` | The selector never matched. Check it with Inspect, raise `timeout_ms`, or look at the page by adding `"text": true` to see what loaded. |
| `the script has a syntax error` | Try the script in the browser console (F12) on the same page first. |
| `result` is `null` or empty | The data wasn't there yet: use `wait_for` instead of `wait_until`, or add `wait_ms`. |
| `code: "bot_check"` | See [Cloudflare](#cloudflare-and-other-bot-checks). |
| `code: "busy"` | Too many requests at once for the open pages. Send fewer at once, close kept pages you don't need, or raise `--max-pages`. |
| `code: "no_page"` | The kept page expired or was closed. Open it again with `url` and `keep`, or raise `keep_ms`. |
| `rbz.exe --headless` quits straight away with exit code 2 | Another RBz (or another program) already uses that port. Use that one, pick another port with `--api-port`, or use `--api-port 0`. |
