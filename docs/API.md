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
- [Examples](#examples)
- [Cloudflare and other bot checks](#cloudflare-and-other-bot-checks)
- [Running it on another PC](#running-it-on-another-pc)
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

- `rbz.exe --api` opens the normal browser with the API on for that run, without changing the setting.
- `--api-port 9300` (or the environment variable `RBZ_API_PORT=9300`) listens on another port. The default is **9223**.

Only one RBz can serve the API on a port. If the browser already serves it and you start `rbz.exe --headless` too, the headless copy notices and quits, so your script can always just try to start it.

The headless copy uses the same profile as the browser, so it has your cookies and sign-ins. It never changes your saved tabs.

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

The API only listens on `127.0.0.1`, so it can't be reached from other computers. It also refuses requests from web pages (anything with an `Origin` header), so a website you visit can't call it either.

## Endpoints

| Method and path | What it does |
| --- | --- |
| `GET /health` | Says whether the API is up: `{"ok": true, "name": "rbz", "version": "0.1.0"}`. No token needed. |
| `POST /scrape` | Loads a page and runs your script. Takes a JSON body ([fields below](#request-fields)). |
| `GET /scrape?url=…&script=…` | The same, with the fields in the query string (URL-encoded). Handy for quick tests in a browser address bar or curl. |
| `POST /shutdown` | Quits a headless RBz. Refused (403) when the API is served by the normal browser window, so a script can't close your browser. |

## Request fields

Only `url` is required.

| Field | Type | Default | Meaning |
| --- | --- | --- | --- |
| `url` | string | (required) | The page to open. Must start with `http://` or `https://`. |
| `script` | string | none | JavaScript to run in the page once it is ready. See [Writing the script](#writing-the-script). Without a script, `result` is `null` (useful with `html` or `text`). |
| `wait_until` | string | `"load"` | When the page counts as loaded: `"domcontentloaded"` (HTML parsed), `"load"` (images and scripts loaded too), or `"networkidle"` (after load, no requests for half a second). |
| `wait_for` | string | none | A CSS selector. Waits until an element matching it exists before running the script. **The most reliable way to wait for data a page fetches with JavaScript.** |
| `wait_ms` | number | `0` | Extra milliseconds to wait after all the above. |
| `timeout_ms` | number | `30000` | Give up after this long (1000 to 300000). |
| `html` | bool | `false` | Add the page's full HTML (`document.documentElement.outerHTML`) to the answer. |
| `text` | bool | `false` | Add the page's visible text (`document.body.innerText`) to the answer. |

The waits happen in this order: `wait_until`, then any bot check clearing, then `wait_for`, then `wait_ms`, then your script.

## The answer

Always JSON:

```json
{
  "ok": true,
  "result": ["Aatrox", "Ahri", "Akali"],
  "url": "https://www.leagueoflegends.com/en-us/champions/",
  "title": "Champions",
  "html": "<html>…",
  "text": "…",
  "elapsed_ms": 2088
}
```

| Field | Meaning |
| --- | --- |
| `ok` | `true` if the page loaded and your script finished without throwing. |
| `result` | What your script returned, as JSON. |
| `error` | Only when `ok` is false: what went wrong, for example `"timed out waiting for .stats-table"`, `"the script has a syntax error"`, or the message your script threw. |
| `url` | Where the page ended up, after redirects. |
| `title` | The page's title. |
| `html`, `text` | Only when you asked for them. Also sent when `ok` is false, which helps you see what the page showed. |
| `elapsed_ms` | How long the whole request took. |

HTTP status codes:

| Status | When |
| --- | --- |
| 200 | The page answered. Check `ok`: a script that threw is still a 200 with `ok: false`. |
| 400 | The request is wrong: no `url`, a body that isn't JSON, an unknown `wait_until`. |
| 401 | Missing or wrong token. |
| 403 | A request from a web page, or `/shutdown` on the normal browser. |
| 404 | Unknown path. |
| 503 | The API was turned off in Settings. |
| 504 | Timed out (`timeout_ms`, or `wait_for` never matched). |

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

**Dialogs and pop-ups** can't get in the way: `alert`, `confirm` and `prompt` do nothing in API pages, and links that open new windows are ignored. The page also believes it is visible on screen, so sites that pause when hidden keep working.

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
2. If it needs a click or never passes, the request ends with `ok: false` and the error `stuck on the site's bot check; open the site once in RBz and pass it there, then try again`.

To fix the second case, **open the site once in the normal RBz window and pass the check there**. The API uses the same profile, so the cookie that proves you passed (it lasts for days to weeks) is used by your scripts too. When it runs out, do it again.

Bot checks are stricter for cloud servers and VPNs. On GitHub's test machines dpm.lol never let the API through, while ordinary sites worked.

## Running it on another PC

To use the API on a friend's PC (or a second computer of yours):

1. Copy `rbz.exe` to that PC. It needs nothing else: Windows 10 and 11 already have the WebView2 runtime.
2. Copy your script (for example `scrape.py`) too, and install Python there if the script needs it.
3. Run `rbz.exe --headless` there, or let the script start it. That PC gets its own token in its own `%APPDATA%\RBz\api-token.txt`, which a script that reads the file picks up by itself.
4. If the sites show bot checks, open them once in RBz on that PC as well: cookies are per PC.

The script has to run on the same PC as RBz, because the API only accepts connections from the PC itself. This is deliberate, so nobody on the network can drive the browser. If you really need to reach it from another computer, use an SSH tunnel rather than opening it up, for example `ssh -L 9223:127.0.0.1:9223 friend-pc`.

## Limits and memory

- At most **4 pages** load at once. More requests wait their turn rather than failing.
- Each page is destroyed as soon as its answer is sent. Pages share the browser's WebView2 processes and are counted in its process limit, so a running scrape adds roughly one page's worth of memory. In headless mode, all WebView2 processes exit shortly after the last job.
- Ads and trackers are blocked in API pages too (when "Block ads and trackers" is on), which makes pages load faster.
- `timeout_ms` is at most 5 minutes per request.
- Pages scraped through the API do not appear in your history and don't change your tabs.

## Troubleshooting

| Problem | Fix |
| --- | --- |
| `Connection refused` | The API isn't running: start `rbz.exe --headless` or turn on Settings › Local API. Check the port if you changed it. |
| `401 missing or wrong token` | Read the token again from `%APPDATA%\RBz\api-token.txt`; it changes if the file was deleted. Make sure there's no extra space or newline. |
| `503 the API is turned off` | Turn Settings › Local API back on. |
| `timed out waiting for …` | The selector never matched. Check it with Inspect, raise `timeout_ms`, or look at the page by adding `"text": true` to see what loaded. |
| `the script has a syntax error` | Try the script in the browser console (F12) on the same page first. |
| `result` is `null` or empty | The data wasn't there yet: use `wait_for` instead of `wait_until`, or add `wait_ms`. |
| `stuck on the site's bot check` | See [Cloudflare](#cloudflare-and-other-bot-checks). |
| `rbz.exe --headless` quits straight away | Another RBz already serves the API on that port. Use that one, or pick another port with `--api-port`. |
