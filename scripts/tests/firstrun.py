"""GUI-only first run: bootstrap, login, add one provider through the wizard,
finish with defaults, then chat on Auto. No API shortcuts for seeding."""
import http.cookiejar, json, os, re, shutil, subprocess, sys, tempfile, threading, time
import urllib.error, urllib.parse, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = sys.argv[1]
WORK = tempfile.mkdtemp(prefix="duskrouter-firstrun-")
PORT, UP = 14611, 14612
BASE = f"http://127.0.0.1:{PORT}"


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _send(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)

    def do_GET(self):
        if self.path.split("?")[0].endswith("/models"):
            return self._send(200, {"object": "list", "data": [{"id": "dummy-1", "object": "model"}]})
        self._send(404, {})

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length") or 0))
        if self.path.endswith("/chat/completions"):
            return self._send(200, {"id": "c", "object": "chat.completion", "created": 1, "model": "dummy-1",
                                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "dummy-ok"}, "finish_reason": "stop"}],
                                    "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}})
        self._send(404, {})


jar = http.cookiejar.CookieJar()
opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))


def req(path, data=None, headers=None, form=False):
    h = dict(headers or {})
    body = None
    if data is not None:
        if form:
            body = urllib.parse.urlencode(data).encode()
            h["Content-Type"] = "application/x-www-form-urlencoded"
            h["Origin"] = BASE
        else:
            body = json.dumps(data).encode()
            h["Content-Type"] = "application/json"
    r = urllib.request.Request(BASE + path, data=body, headers=h)
    try:
        with opener.open(r, timeout=15) as resp:
            return resp.status, resp.read().decode("utf-8", "replace"), resp.geturl()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace"), path


def csrf_of(html):
    m = re.search(r'name="_csrf" value="([^"]*)"', html)
    return m.group(1) if m else ""


shutil.rmtree(WORK, ignore_errors=True)
os.makedirs(WORK)
mock = ThreadingHTTPServer(("127.0.0.1", UP), Mock)
threading.Thread(target=mock.serve_forever, daemon=True).start()
env = dict(os.environ, DUSKROUTER_DATA_DIR=WORK, RUST_LOG="warn")
env.pop("DUSKROUTER_S10_API_KEY", None)
srv = subprocess.Popen([BIN, "serve", "--listen", f"127.0.0.1:{PORT}"], env=env,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
try:
    for _ in range(60):
        time.sleep(0.25)
        try:
            if req("/healthz")[0] == 200:
                break
        except Exception:
            pass
    token = open(os.path.join(WORK, "setup-token")).read().strip()
    st, body, _ = req("/api/auth/bootstrap", {"token": token, "username": "firstrun", "password": "testpass-firstrun-1"})
    master = json.loads(body).get("masterKey") or json.loads(body).get("key")
    print("bootstrap", st, bool(master))
    st, _, url = req("/gui/login", {"username": "firstrun", "password": "testpass-firstrun-1"}, form=True)
    print("login", st, url.replace(BASE, ""))
    st, html, _ = req("/gui/wizard?step=2")
    st, html2, url = req("/gui/providers", {
        "_csrf": csrf_of(html), "from_wizard": "1", "id": "mockprov", "type": "openai-compat",
        "name": "Mock", "baseUrl": f"http://127.0.0.1:{UP}/v1", "apiKey": "sk-mock"}, form=True)
    print("wizard add provider", st, url.replace(BASE, "")[:80])
    st, html3, _ = req("/gui/wizard?step=3")
    st, html4, url = req("/gui/wizard/finish", {"_csrf": csrf_of(html3), "key_name": "", "profile": "Chat"}, form=True)
    m = re.search(r"sk-dkr-[A-Za-z0-9_\-]{8,}", html4)
    print("wizard finish", st, "chat key shown:", bool(m))
    auth = {"Authorization": "Bearer " + (m.group(0) if m else master)}
    st, body, _ = req("/api/config", headers={"Authorization": "Bearer " + master})
    cfg = json.loads(body)
    cfg = cfg.get("config", cfg)
    print("auto tiers", json.dumps((cfg.get("auto") or {}).get("tiers")))
    print("mode", (cfg.get("auto") or {}).get("mode") or cfg.get("mode"))
    st, body, _ = req("/v1/models", headers=auth)
    print("models", st, [d["id"] for d in json.loads(body).get("data", [])])
    st, body, _ = req("/v1/chat/completions", {"model": "Auto", "messages": [{"role": "user", "content": "say hi"}]}, headers=auth)
    print("chat Auto", st, body[:260])
finally:
    srv.terminate()
    srv.wait(timeout=10)
    mock.shutdown()
