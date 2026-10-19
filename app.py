"""VLC Remote: a tiny web page that lets friends play / pause / seek the VLC on this PC.

The page talks to this server and this server talks to VLC's built-in web interface,
so the VLC password never leaves the machine and only the actions listed in ACTIONS
can be triggered.

    python app.py                  # server only (VLC must already have its web interface on)
    python app.py --vlc --tunnel   # also start VLC and a public Cloudflare tunnel (what start.bat runs)
    python app.py --vlc video.mp4  # files after the flags are opened in the VLC it starts
"""
import base64
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent
CONFIG_PATH = Path(os.environ.get("VLC_REMOTE_CONFIG") or ROOT / "config.json")
DEFAULT_CONFIG = {
    "host": "127.0.0.1",
    "port": 8765,
    "vlc_url": "http://127.0.0.1:8090",
    "vlc_password": "",
    "vlc_path": r"C:\Program Files\VideoLAN\VLC\vlc.exe",
    "access_key": "",
}
CONFIG = {}

# What the page may ask for -> VLC web-interface query. Nothing else is forwarded.
ACTIONS = {
    "play": {"command": "pl_forceresume"},
    "pause": {"command": "pl_forcepause"},
    "back60": {"command": "seek", "val": "-60S"},
    "back10": {"command": "seek", "val": "-10S"},
    "fwd10": {"command": "seek", "val": "+10S"},
    "fwd60": {"command": "seek", "val": "+60S"},
}
# VLC's volume scale is 0..512 where 256 is 100%; never let the page go above 100%.
VOLUME_ACTIONS = {"vol_up": 20, "vol_down": -20}
VOLUME_MAX = 256

# cloudflared also logs https://api.trycloudflare.com/... when something fails; that is not our link.
TUNNEL_LINK = re.compile(r"https://(?!api\.)[a-z0-9-]+\.trycloudflare\.com")

LAST = {"who": "", "action": "", "at": 0}


def load_config():
    config = dict(DEFAULT_CONFIG)
    existed = CONFIG_PATH.exists()
    if existed:
        config.update(json.loads(CONFIG_PATH.read_text(encoding="utf-8")))
    changed = not existed
    if not config["access_key"]:
        config["access_key"] = secrets.token_urlsafe(16)
        changed = True
    if not config["vlc_password"]:
        config["vlc_password"] = input("Choose a password for VLC's web interface (letters and digits): ").strip()
        changed = True
    if changed:
        CONFIG_PATH.write_text(json.dumps(config, indent=2), encoding="utf-8")
    return config


def vlc_status(params=None):
    """Ask VLC for its status, optionally running a command first (status.json does both)."""
    url = CONFIG["vlc_url"].rstrip("/") + "/requests/status.json"
    if params:
        url += "?" + urllib.parse.urlencode(params)
    token = base64.b64encode(f":{CONFIG['vlc_password']}".encode()).decode()
    request = urllib.request.Request(url, headers={"Authorization": f"Basic {token}"})
    try:
        with urllib.request.urlopen(request, timeout=3) as response:
            data = json.loads(response.read())
    except urllib.error.HTTPError as error:
        return {"ok": False, "error": "vlc_auth" if error.code == 401 else "vlc_down"}
    except (OSError, ValueError):
        return {"ok": False, "error": "vlc_down"}
    meta = data.get("information", {}).get("category", {}).get("meta", {})
    return {
        "ok": True,
        "state": data.get("state"),
        "time": data.get("time"),
        "length": data.get("length"),
        "volume": data.get("volume"),
        "title": meta.get("title") or meta.get("filename") or "",
    }


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # actions are logged explicitly in do_POST

    def send_json(self, code, payload):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        sent = self.headers.get("X-Key", "").encode()
        return secrets.compare_digest(sent, CONFIG["access_key"].encode())

    def visitor(self):
        name = urllib.parse.unquote(self.headers.get("X-Name", ""))
        return "".join(ch for ch in name if ch.isprintable()).strip()[:20]

    def route(self):
        return urllib.parse.urlsplit(self.path).path

    def do_GET(self):
        route = self.route()
        if route in ("/", "/index.html"):
            body = (ROOT / "index.html").read_bytes()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            self.end_headers()
            self.wfile.write(body)
        elif route == "/api/status":
            if not self.authorized():
                return self.send_json(401, {"ok": False, "error": "unauthorized"})
            self.send_json(200, {**vlc_status(), "last": LAST if LAST["action"] else None})
        else:
            self.send_json(404, {"ok": False, "error": "not_found"})

    def do_POST(self):
        if not self.authorized():
            return self.send_json(401, {"ok": False, "error": "unauthorized"})
        action = self.route().removeprefix("/api/")
        if action in VOLUME_ACTIONS:
            status = vlc_status()
            if status["ok"]:
                target = (status["volume"] or 0) + VOLUME_ACTIONS[action]
                target = min(max(target, 0), VOLUME_MAX)
                status = vlc_status({"command": "volume", "val": str(target)})
        elif action in ACTIONS:
            status = vlc_status(ACTIONS[action])
        else:
            return self.send_json(404, {"ok": False, "error": "unknown_action"})
        if status["ok"]:
            who = self.visitor()
            LAST.update(who=who, action=action, at=int(time.time()))
            print(f"{time.strftime('%H:%M:%S')}  {who or '?'}  {action}", flush=True)
        self.send_json(200, {**status, "last": LAST if LAST["action"] else None})


class Server(ThreadingHTTPServer):
    # On Windows SO_REUSEADDR lets a second copy bind the same port and share requests with the first.
    allow_reuse_address = False


def find_vlc():
    candidates = [CONFIG["vlc_path"], r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe", shutil.which("vlc")]
    return next((path for path in candidates if path and Path(path).is_file()), None)


def ensure_vlc(files):
    """Make sure a VLC with the web interface is up, starting one if needed."""
    status = vlc_status()
    if status["ok"]:
        print("VLC is already running with its web interface; using it.")
        if files:
            print("Open the video in that VLC window; files given to this command are ignored.")
        return
    if status["error"] == "vlc_auth":
        print("A VLC is already on that port but rejects the password in config.json.")
        print("Close that VLC window and run this again.")
        return
    exe = find_vlc()
    if not exe:
        print("VLC was not found. Set vlc_path in config.json, or start VLC with its web interface yourself.")
        return
    address = urllib.parse.urlsplit(CONFIG["vlc_url"])
    subprocess.Popen(
        [
            exe,
            "--no-one-instance",
            "--extraintf", "http",
            "--http-host", address.hostname or "127.0.0.1",
            "--http-port", str(address.port or 8080),
            "--http-password", CONFIG["vlc_password"],
            *files,
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    for _ in range(20):
        time.sleep(0.5)
        if vlc_status()["ok"]:
            print("VLC is up.")
            return
    print("VLC was started but its web interface is not answering yet; check the VLC window.")


def announce_link(line, key):
    """Print (and copy to the clipboard) the friends link if this cloudflared log line has the tunnel URL."""
    found = TUNNEL_LINK.search(line)
    if not found:
        return False
    link = f"{found.group(0)}/#{key}"
    print(f"\nFriends link:  {link}\n", flush=True)
    try:
        subprocess.run(["clip"], input=link.encode(), check=True, timeout=5)
        print("(The link was copied to the clipboard.)", flush=True)
    except (OSError, subprocess.SubprocessError):
        pass
    return True


def start_tunnel(port, key):
    """Run a Cloudflare quick tunnel and announce the friends link once it is up."""
    try:
        process = subprocess.Popen(
            ["cloudflared", "tunnel", "--url", f"http://127.0.0.1:{port}"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except FileNotFoundError:
        print("cloudflared was not found; install it or start a tunnel yourself.")
        return None

    def watch():
        announced = False
        for line in process.stderr:  # keep draining so the pipe never fills up
            if not announced:
                announced = announce_link(line, key)

    threading.Thread(target=watch, daemon=True).start()
    return process


def main():
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    CONFIG.update(load_config())
    try:
        server = Server((CONFIG["host"], CONFIG["port"]), Handler)
    except OSError:
        sys.exit(f"Port {CONFIG['port']} is already in use. Is VLC Remote already running? Close that window and try again.")
    local = f"http://{CONFIG['host']}:{CONFIG['port']}"
    print(f"VLC Remote is running at {local}")
    print(f"Access key: {CONFIG['access_key']}")
    print(f"Local test link: {local}/#{CONFIG['access_key']}")
    if "--vlc" in sys.argv:
        ensure_vlc([arg for arg in sys.argv[1:] if not arg.startswith("--")])
    tunnel = start_tunnel(CONFIG["port"], CONFIG["access_key"]) if "--tunnel" in sys.argv else None
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        if tunnel:
            tunnel.terminate()


if __name__ == "__main__":
    main()
