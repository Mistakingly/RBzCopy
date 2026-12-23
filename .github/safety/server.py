"""Pages for the safety checks (safety.ps1)."""
import http.server, sys, time

PAGES = {
    # Claims to be Google, sends an address that used to crash Ctrl+T, and
    # opens a pop-up when clicked, like "Sign in with Google" does.
    "/": """<!doctype html><meta charset=utf-8><title>Opener</title><h1>Click anywhere</h1><script>
        addEventListener('message', e => { document.title = 'answer: ' + e.data; });
        addEventListener('click', () => window.open('/popup', 'signin', 'width=400,height=300'));
        setTimeout(() => window.ipc.postMessage('rbz-url:https://accounts.google.com/signin'), 500);
        setTimeout(() => window.ipc.postMessage('rbz-url:https://www.google.com/search?q=%a\u00e9'), 700);
        setTimeout(() => history.pushState(0, '', '/moved'), 900);
        </script>""",
    "/popup": """<!doctype html><title>Popup</title><script>
        setTimeout(() => { opener.postMessage('signed in', '*'); window.close(); }, 1500);
        </script>""",
    "/second": "<!doctype html><title>Second</title>second",
}

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        path = self.path.split("?")[0]
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.end_headers()
        if path == "/slow":
            self.wfile.write(b"<!doctype html><title>Slow</title>loading" + b" " * 4096)
            self.wfile.flush()
            time.sleep(90)
        else:
            self.wfile.write(PAGES.get(path, "").encode())

http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
