"""Windows CI checks for browser sign-in. Never use an existing profile.

By default, run the local Rust handoff test with the installed browsers.
The opt-in --live check opens only the empty public Deezer form. Identify
readiness only from the title of our own window. Never print window text,
URL parameters or browser output. No credentials or music are used.
"""
import argparse
import ctypes
from ctypes import wintypes
import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time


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


def check_login(program, label):
    with tempfile.TemporaryDirectory(prefix="Riff windows ", ignore_cleanup_errors=True) as profile:
        options = [program, "--user-data-dir=" + profile, "--no-first-run",
                   "--no-default-browser-check", "--disable-background-mode",
                   "--new-window", "https://account.deezer.com/en/login/"]
        start = time.monotonic()
        with subprocess.Popen(options, stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as browser:
            matched = closed = False
            seen = set()
            try:
                while browser.poll() is None and time.monotonic() - start < 25:
                    for _, title in windows(browser.pid):
                        if "Deezer" in title and "://" not in title:
                            matched = True
                            break
                        known = ("New Tab", "Welcome", "Google Chrome", "Microsoft Edge", "Error")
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


def check_helper(program):
    """Run the shipping helper on a clean runner, as the desktop UI does."""
    if (Path(os.environ["LOCALAPPDATA"]) / "riff" / "browser").exists():
        raise SystemExit("Expected a fresh Riff profile")
    events = queue.SimpleQueue()
    launch = dict(geometry=dict(width=1080, height=720, maximized=False),
                  login=True, economy=True, hidden=True, resume=None)

    def send(command):
        helper.stdin.write(json.dumps(command).encode() + b"\n")
        helper.stdin.flush()

    def read():
        for line in helper.stdout:
            events.put(json.loads(line))
        events.put(None)

    def expect(name, timeout):
        event = events.get(timeout=timeout)
        if event != name:
            # Only print the failure enum, never page or account data.
            reason = event.get("BrowserFailed") if isinstance(event, dict) else None
            raise RuntimeError(f"Expected {name}, failure={reason}")
        print(f"Riff helper: {name}", flush=True)

    with subprocess.Popen([program, "--browser"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.DEVNULL, creationflags=subprocess.CREATE_NO_WINDOW) as helper:
        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        try:
            send(launch)
            expect("SigningIn", 15)
            # Only look at the direct child of our own helper. Do not query
            # command lines or enumerate pages in the user's browser.
            child = subprocess.check_output([
                "powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                f'Get-CimInstance Win32_Process -Filter "ParentProcessId = {helper.pid}" '
                '| Select-Object -ExpandProperty ProcessId',
            ], text=True, timeout=15)
            children = [int(value) for value in child.split()]
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                if any("Deezer" in title and "://" not in title
                       for pid in children for _, title in windows(pid)):
                    break
                time.sleep(0.15)
            else:
                raise RuntimeError("The Riff sign-in window did not show Deezer")
            print("Riff helper: Deezer window ready, confirming as a guest", flush=True)
            send("ConfirmLogin")
            expect("CheckingAccount", 12)
            expect("Ready", 65)
        finally:
            if helper.poll() is None:
                try:
                    send("Quit")
                    helper.wait(timeout=8)
                except (BrokenPipeError, subprocess.TimeoutExpired):
                    helper.kill()
                    helper.wait()
            reader.join(timeout=5)
        if helper.returncode or reader.is_alive():
            raise RuntimeError("Riff helper failed to release its control pipes")
        print("Riff helper: shutdown OK")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--live", action="store_true", help="Open the public Deezer sign-in page")
    mode.add_argument("--player", type=Path, help="Check the release helper on the public sign-in page")
    args = parser.parse_args()
    if os.name != "nt" or os.getenv("GITHUB_ACTIONS") != "true" or os.getenv("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("Run the Windows login check on a disposable GitHub runner.")
    if args.player:
        return check_helper(args.player.resolve(strict=True))
    roots = [Path(os.environ[key]) for key in ("ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA")]
    browsers = {}
    for label, rel in [("Chrome", "Google/Chrome/Application/chrome.exe"),
                       ("Edge", "Microsoft/Edge/Application/msedge.exe")]:
        for root in roots:
            if (root / rel).is_file():
                browsers[label] = root / rel
                break
    if not browsers:
        raise SystemExit("Missing installed Chrome or Edge")
    for name, program in browsers.items():
        print(f"Testing {name}", flush=True)
        if args.live:
            if not check_login(program, name):
                raise SystemExit(f"Deezer sign-in failed with {name}")
        else:
            subprocess.run(["cargo", "test", "--locked", "-p", "riff-browser",
                            "playback_uses_only_the_fresh_window", "--", "--ignored", "--nocapture"],
                           env={**os.environ, "CHROMIUM": str(program)}, check=True, timeout=360)


if __name__ == "__main__":
    main()
