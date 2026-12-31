"""Opt-in Windows CI check for browser sign-in. Never use an existing profile.

Open the public, empty Deezer form and a disposable local page. Identify
readiness only from the titles of our own windows. Never print window text,
URL parameters or browser output. Do not enter credentials or start playback.
"""
import ctypes
from ctypes import wintypes
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import tempfile
import threading
import time


class Fixture(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b"<!doctype html><title>Riff window test</title><p>Ready</p>"
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def windows(pid):
    api = ctypes.windll.user32
    result = []

    @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    def visit(handle, _):
        hwnd = wintypes.HWND(handle)
        owner = wintypes.DWORD()
        api.GetWindowThreadProcessId(hwnd, ctypes.byref(owner))
        if owner.value == pid and api.IsWindowVisible(hwnd):
            title = ctypes.create_unicode_buffer(256)
            api.GetWindowTextW(hwnd, title, len(title))
            result.append((hwnd, title.value))
        return True

    api.EnumWindows(visit, 0)
    return result


def check(program, label, url, marker, offline):
    with tempfile.TemporaryDirectory(prefix="Riff windows ", ignore_cleanup_errors=True) as profile:
        options = [program, "--user-data-dir=" + profile, "--no-first-run",
                   "--no-default-browser-check", "--disable-background-mode"]
        if offline:
            options.append("--disable-background-networking")
        start = time.monotonic()
        with subprocess.Popen([*options, "--new-window", url], stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as browser:
            matched = closed = False
            seen = set()
            try:
                while browser.poll() is None and time.monotonic() - start < 25:
                    for _, title in windows(browser.pid):
                        if marker in title and "://" not in title:
                            matched = True
                            break
                        known = ("New Tab", "Welcome", "Chrome for Testing", "Google Chrome",
                                 "Microsoft Edge", "127.0.0.1", "Administrator", "Error")
                        seen.add(next((k for k in known if k in title), "other" if title else "empty"))
                    if matched:
                        break
                    time.sleep(0.15)
            finally:
                elapsed = time.monotonic() - start
                if browser.poll() is None:
                    for handle, _ in windows(browser.pid):
                        ctypes.windll.user32.PostMessageW(handle, 0x0010, 0, 0)  # WM_CLOSE
                    try:
                        closed = browser.wait(timeout=8) == 0
                    except subprocess.TimeoutExpired:
                        browser.kill()
                        browser.wait()
                print(f"{label}: page={matched}, closed={closed}, before={sorted(seen)}, "
                      f"time={elapsed:.1f}s, exit={browser.returncode}", flush=True)
            return matched and closed


def main():
    if os.name != "nt" or os.getenv("GITHUB_ACTIONS") != "true" or os.getenv("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("Use the manual Windows login check on a disposable GitHub runner.")
    roots = [Path(os.environ[key]) for key in ("ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA")]
    browsers = {}
    for label, rel in [("Chrome", "Google/Chrome/Application/chrome.exe"),
                       ("Edge", "Microsoft/Edge/Application/msedge.exe")]:
        for root in roots:
            if (root / rel).is_file():
                browsers[label] = root / rel
                break
    browsers["Chrome for Testing"] = Path(os.environ["CHROMIUM"])
    results = {}
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for name, program in browsers.items():
                local = check(program, name + " local", f"http://127.0.0.1:{server.server_port}/",
                              "Riff window test", True)
                login = check(program, name + " sign-in", "https://account.deezer.com/en/login/",
                              "Deezer", False)
                results[name] = local and login
        finally:
            server.shutdown()
    if not any(results.get(name) for name in ("Chrome", "Edge")):
        raise SystemExit("Could not verify an installed Windows browser")


if __name__ == "__main__":
    main()
