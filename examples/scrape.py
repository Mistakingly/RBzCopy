"""Scrape a JavaScript-heavy page through RBz's local API.

Start RBz with the API on first: either turn on Settings > "Local API" in the
browser, or run `rbz.exe --headless` (no window, API only). The token is in
%APPDATA%\\RBz\\api-token.txt (Settings > "Copy API token" copies it).

Needs only the Python standard library:  python scrape.py
"""

import json
import os
import pathlib
import subprocess
import time
import urllib.request

API = "http://127.0.0.1:9223"
RBZ_EXE = r"C:\path\to\rbz.exe"  # only used if RBz isn't already running


def token():
    path = pathlib.Path(os.environ.get("APPDATA", "")) / "RBz" / "api-token.txt"
    return os.environ.get("RBZ_API_TOKEN") or path.read_text().strip()


def api_up():
    try:
        urllib.request.urlopen(API + "/health", timeout=1)
        return True
    except OSError:
        return False


def ensure_running():
    """Starts a headless RBz if no RBz is serving the API yet."""
    if api_up():
        return
    subprocess.Popen([RBZ_EXE, "--headless"])
    for _ in range(50):
        if api_up():
            return
        time.sleep(0.2)
    raise RuntimeError("RBz did not start")


def scrape(url, script=None, **options):
    """Opens `url` out of sight, waits, runs `script` and returns the answer.

    options: wait_for (CSS selector), wait_until ("load", "domcontentloaded",
    "networkidle"), wait_ms, timeout_ms, html (bool), text (bool).
    """
    body = dict(url=url, script=script, **options)
    request = urllib.request.Request(
        API + "/scrape",
        data=json.dumps(body).encode(),
        headers={"Authorization": "Bearer " + token(), "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=(options.get("timeout_ms", 30000) / 1000) + 10) as r:
        answer = json.load(r)
    if not answer["ok"]:
        raise RuntimeError(answer["error"])
    return answer


if __name__ == "__main__":
    ensure_running()

    # 1. Any value the script returns comes back as JSON.
    page = scrape(
        "https://www.leagueoflegends.com/en-us/champions/",
        wait_until="networkidle",
        script="""
            const names = [...document.querySelectorAll('a[href*="/champions/"]')]
                .map(a => a.innerText.trim()).filter(Boolean);
            return [...new Set(names)];
        """,
    )
    print(len(page["result"]), "champions, e.g.", page["result"][:5])

    # 2. Wait for an element that JavaScript adds, then read it.
    page = scrape(
        "https://dpm.lol/",
        wait_for="body",
        wait_ms=2000,
        script="document.title",
        html=True,
    )
    print(page["title"], "-", len(page["html"]), "characters of HTML")
