#!/usr/bin/env python3
"""Exercise local FLAC, MPRIS and keyboard shortcuts under Xvfb on Linux."""
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

PLAYER = "org.mpris.MediaPlayer2.Player"
RATE = 44_100


def fixture_player():
    """Report one web song, then simulate a helper crash during the switch to FLAC."""
    def send(event):
        print(json.dumps(event), flush=True)

    root = Path.home()
    json.loads(sys.stdin.readline())
    with (root / "helper-starts").open("a", encoding="utf-8") as log:
        log.write("start\n")
    send("Ready")
    send({"Page": {"player": True, "resume": None}})
    send({"Snapshot": {"signed_in": True, "profile_id": 42}})
    for line in sys.stdin:
        command = json.loads(line)
        if command == {"Track": 17}:
            send({"Snapshot": dict(signed_in=True, profile_id=42, track_id=17, state="playing",
                                   title="Web test", artist="Riff", duration=12000, format="flac")})
        elif command == {"Control": "pause"}:
            (root / "helper-exit").touch()
            return 1
        elif command == "Quit":
            break
    return 0


def seed(root):
    config, data = root / "config/riff", root / "data/riff"
    for folder in (config, data, root / "run", root / "config/pulse"):
        folder.mkdir(parents=True, mode=0o700)
    # No hardware fallback if the isolated server fails.
    (root / "alsa.conf").write_text("pcm.!default { type null }\n", "utf-8")
    (config / "settings.json").write_text(json.dumps({
        "start_player": True, "minimize_on_close": False, "check_updates": False, "returning": True,
    }), "utf-8")
    songs = []
    for index in (1, 2):
        path = root / f"Silence {index}.flac"
        subprocess.run(["flac", "--silent", "--force-raw-format", "--endian=little", "--channels=2",
                        "--bps=16", "--sample-rate=44100", "--sign=signed", "-o", path, "-"],
                       input=bytes(44100 * 4 * 12), check=True)
        songs.append(dict(id=0, local=str(path), title=path.stem, artist="Riff", artist_id=0,
                          album="", album_id=0, duration=12, readable=True, explicit=False, cover=""))
    library = data / "music.json"
    web = dict(songs[0], id=17, title="Web test", local=None)
    queue = {"tracks": [web, *songs], "cursor": 0}
    library.write_text(json.dumps({"files": songs, "library": {"queue": queue}}),
                       "utf-8")
    return library


def transition_files(root, library, fade):
    """Two independent test levels in opposite channels, encoded as 16- and 24-bit FLAC."""
    config = root / "config/riff/settings.json"
    settings = json.loads(config.read_text("utf-8"))
    settings["crossfade"] = fade
    config.write_text(json.dumps(settings), "utf-8")
    songs = []
    for bits, frame in [(16, struct.pack("<hh", 8192, 0)), (24, bytes.fromhex("000000000020"))]:
        path = root / f"Signal {bits}.flac"
        subprocess.run(["flac", "--silent", "--force", "--force-raw-format", "--endian=little",
                        "--channels=2", f"--bps={bits}", f"--sample-rate={RATE}", "--sign=signed",
                        "-o", path, "-"], input=frame * (RATE * 2), check=True)
        songs.append(dict(id=0, local=str(path), title=path.stem, artist=f"Source {bits}", artist_id=0,
                          album="", album_id=0, duration=2, readable=True, explicit=False, cover=""))
    library.write_text(json.dumps({"files": songs, "library": {"queue": {"tracks": songs, "cursor": 0}}}),
                       "utf-8")


def verify_transition(pcm, seconds):
    # Ignore silence before the first track and after the last one. Any
    # silent frame or discontinuity *between* the two plateaus is a failure.
    frames = list(struct.iter_unpack("<hh", pcm[:len(pcm) // 4 * 4]))
    first = next((i for i, (l, r) in enumerate(frames) if l > 8000 and r < 100), None)
    last = next((i for i in reversed(range(len(frames))) if frames[i][1] > 8000), None)
    if first is None or last is None:
        raise RuntimeError(f"Incomplete signal: start {first}, end {last} ({seconds}s)")
    frames = frames[first:last + 1]
    if len(frames) != (4 - seconds) * RATE:
        silent = [i for i, f in enumerate(frames) if max(f) < 10]
        raise RuntimeError(f"Unexpected {len(frames)} frames at {seconds}s, {len(silent)} silent "
                           f"({silent[:1]} to {silent[-1:]}), {sum(l>0 and r>0 for l,r in frames)} mixed")
    if not seconds and next(i for i, pair in enumerate(frames) if pair[1] > 4) != 2 * RATE:
        raise RuntimeError("Track boundary moved")
    overlap = 0
    previous = frames[0]
    for index, (left, right) in enumerate(frames):
        power = (left * left + right * right) ** 0.5
        if abs(power - 8192) > 4:
            raise RuntimeError(f"Gap or peak at frame {index}: {left}, {right}")
        if left > 2 and right > 2:
            overlap += 1
        if left > previous[0] + 2 or right < previous[1] - 2:
            raise RuntimeError(f"Mix reversed at frame {index}")
        previous = left, right
    if abs(overlap - RATE * seconds) > (24 if seconds else 0):
        raise RuntimeError(f"Expected {seconds}s crossfade, got {overlap} frames")
    print(f"16 → 24 bit FLAC: {len(frames)} stereo frames, {overlap} mixed, zero gaps")


def run(binary, root):
    library = seed(root)
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), XDG_CACHE_HOME=str(root / "cache"),
               XDG_RUNTIME_DIR=str(root / "run"), SLINT_BACKEND="winit-software",
               SLINT_SCALE_FACTOR="1", LANG="C.UTF-8",
               ALSA_CONFIG_PATH=str(root / "alsa.conf"), PULSE_SERVER=f"unix:{root}/run/native",
               PULSE_COOKIE=str(root / "config/pulse/cookie"))
    for name in ("WAYLAND_DISPLAY", "PULSE_RUNTIME_PATH", "PULSE_SINK"):
        env.pop(name, None)
    children = []

    def spawn(*args):
        process = subprocess.Popen(args, env=env)
        children.append(process)
        return process

    def output(*cmd):
        return subprocess.check_output(cmd, text=True, env=env, stderr=subprocess.DEVNULL, timeout=3).strip()

    def until(description, check):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            for proc in children:
                if proc.poll() is not None:
                    raise RuntimeError(f"{proc.args[0]} exited with {proc.returncode}")
            try:
                if check():
                    return
            except subprocess.CalledProcessError:
                pass  # The window or D-Bus service may still be starting.
            time.sleep(0.1)
        raise TimeoutError(description)

    def mpris(method, *args):
        return output("gdbus", "call", "--session", "--dest", "org.mpris.MediaPlayer2.riff",
                      "--object-path", "/org/mpris/MediaPlayer2", "--method", method, *args)

    def prop(name):
        return mpris("org.freedesktop.DBus.Properties.Get", PLAYER, name)

    def set_prop(name, value):
        mpris("org.freedesktop.DBus.Properties.Set", PLAYER, name, f"<{value}>")

    def saved_modes(shuffle, repeat):
        queue = json.loads(library.read_text("utf-8"))["library"]["queue"]
        return queue.get("shuffle") is shuffle and queue.get("repeat") == repeat

    def key(name):
        output("xdotool", "key", name)

    def active():
        return output("xdotool", "getactivewindow", "getwindowname")

    try:
        # Use a private socket and load only a null sink and its local control protocol.
        pulse = ["pulseaudio", "--daemonize=no", "--exit-idle-time=-1", "--use-pid-file=no",
                 "--log-level=error", "-n"]
        if env.get("PULSE_MODULE_PATH"):
            pulse.extend(["-p", env["PULSE_MODULE_PATH"]])
        spawn(*pulse, "-L", "module-null-sink sink_name=riff_test rate=44100 channels=2",
              "-L", f"module-native-protocol-unix socket={root}/run/native")
        until("audio server", lambda: "riff_test" in output("pactl", "list", "short", "sinks"))
        spawn("openbox", "--sm-disable")
        until("window manager", lambda: output("xdotool", "get_desktop") == "0")
        # Riff resolves the helper relative to its own executable. Never
        # overwrite the installed helper or use the real Deezer service.
        shutil.copy2(binary, root / "riff")
        shutil.copyfile(__file__, root / "riff-player")
        (root / "riff-player").chmod(0o700)
        app = spawn(root / "riff")
        until("studio", lambda: active() == "Riff")
        key("space")
        until("web player", lambda: "Web test" in prop("Metadata"))
        key("ctrl+Right")
        until("web helper exited", lambda: (root / "helper-exit").exists())
        until("play", lambda: "Playing" in prop("PlaybackStatus"))
        until("first track", lambda: "Silence 1" in prop("Metadata"))
        until("private audio output", lambda: output("pactl", "list", "short", "sink-inputs"))
        audio_stream = output("pactl", "list", "short", "sink-inputs").split()[0]
        key("space")
        until("pause", lambda: "Paused" in prop("PlaybackStatus"))
        # Five preference tabs and the Close button. The first Tab should
        # never land on an invisible focus target or in the library sidebar.
        key("ctrl+comma")
        output("xdotool", "key", "--repeat", "6", "--delay", "70", "Tab")
        key("Return")
        key("space")
        until("resume after keyboard navigation", lambda: "Playing" in prop("PlaybackStatus"))
        key("space")
        until("pause after keyboard navigation", lambda: "Paused" in prop("PlaybackStatus"))
        key("ctrl+k")
        key("space")
        key("Right")
        if "Paused" not in prop("PlaybackStatus") or "Silence 1" not in prop("Metadata"):
            raise RuntimeError("Search input controlled playback")
        # The default layout puts Mute just before the volume slider.
        wid = output("xdotool", "getactivewindow")
        size = dict(line.split("=", 1) for line in output("xdotool", "getwindowgeometry",
                                                         "--shell", wid).splitlines())
        x, y = int(size["WIDTH"]) - 128, int(size["HEIGHT"]) - 42
        output("xdotool", "mousemove", "--window", wid, str(x), str(y), "click", "1")
        until("mute by mouse", lambda: "0.0" in prop("Volume"))
        key("ctrl+shift+m")
        until("unmute after leaving search", lambda: "1.0" in prop("Volume"))
        set_prop("Shuffle", "true")
        until("shuffle enabled", lambda: "true" in prop("Shuffle"))
        set_prop("LoopStatus", "'Track'")
        until("repeat current", lambda: "Track" in prop("LoopStatus"))
        until("queue modes saved", lambda: saved_modes(True, "One"))
        set_prop("Shuffle", "false")
        set_prop("LoopStatus", "'None'")
        until("normal playback", lambda: "false" in prop("Shuffle") and "None" in prop("LoopStatus"))
        until("queue modes reset", lambda: saved_modes(False, "Off"))
        mpris(PLAYER + ".Play")
        until("MPRIS play", lambda: "Playing" in prop("PlaybackStatus"))
        key("Right")
        until("seek by 5s", lambda: int(re.search(r"int64 (\d+)", prop("Position"))[1]) >= 4_900_000)
        mpris(PLAYER + ".Seek", "5800000")
        until("automatic queue advance", lambda: "Silence 2" in prop("Metadata"))
        key("ctrl+l")
        key("ctrl+m")
        until("mini player", lambda: active() == "Riff Mini")
        key("Escape")
        until("return to studio", lambda: active() == "Riff")
        mpris(PLAYER + ".Previous")
        until("previous", lambda: "Silence 1" in prop("Metadata"))
        if output("pactl", "list", "short", "sink-inputs").split()[0] != audio_stream:
            raise RuntimeError("The device reopened during an automatic transition or Previous")
        key("ctrl+s")
        key("ctrl+s")
        until("smart shuffled", lambda: json.loads(library.read_text("utf-8"))["library"]["queue"].get("smart"))
        key("ctrl+d")
        until("DJ in control", lambda: "false" in prop("Shuffle"))
        key("ctrl+d")
        until("original order restored", lambda: "true" in prop("Shuffle"))
        key("ctrl+s")
        until("cycle back to natural order", lambda: "false" in prop("Shuffle"))
        if output("pactl", "list", "short", "sink-inputs").split()[0] != audio_stream:
            raise RuntimeError("DJ or a shuffle setting reopened the active audio device")
        mpris("org.mpris.MediaPlayer2.Quit")
        if app.wait(timeout=5) != 0:
            raise RuntimeError("Riff did not exit cleanly")
        saved = json.loads(library.read_text("utf-8"))["library"]
        if (root / "helper-starts").read_text("utf-8") != "start\n":
            raise RuntimeError("Unexpected web player restart during local playback")
        for field, names in (("favorites", ["Silence 2"]), ("history", ["Silence 1", "Silence 2", "Web test"])):
            if [x["title"] for x in saved[field]] != names:
                raise RuntimeError(f"Unexpected {field}")
        print("Local FLAC, helper failure, MPRIS, seeking, hotkeys, queue, mini player and library passed")
        children.remove(app)
        for mode, seconds in (("gapless", 0), ("crossfade", 1), ("DJ", 1)):
            transition_files(root, library, 1 if mode == "crossfade" else 0)
            app = spawn(root / "riff")
            until("new studio window", lambda: active() == "Riff" and
                  int(output("xdotool", "getactivewindow", "getwindowpid")) == app.pid)
            with tempfile.TemporaryFile() as recording:
                recorder = subprocess.Popen(
                    ["parec", "--device=riff_test.monitor", "--raw", "--format=s16le",
                     f"--rate={RATE}", "--channels=2", "--latency-msec=90"],
                    env=env, stdout=recording)
                children.append(recorder)
                until("monitor recording", lambda: output("pactl", "list", "short", "source-outputs"))
                key("ctrl+j")
                output("xdotool", "key", "--delay", "120", "ctrl+d" if mode == "DJ" else "space")
                until("16-bit playback", lambda: "Signal 16" in prop("Metadata"))
                until("24-bit playback", lambda: "Signal 24" in prop("Metadata"))
                until("end of queue", lambda: "Paused" in prop("PlaybackStatus"))
                time.sleep(0.25)
                recorder.terminate()
                recorder.wait(timeout=5)
                children.remove(recorder)
                recording.seek(0)
                print(mode, end=" · ")
                verify_transition(recording.read(), seconds)
            mpris("org.mpris.MediaPlayer2.Quit")
            if app.wait(timeout=5) != 0:
                raise RuntimeError("Riff did not exit after transition")
            children.remove(app)
    finally:
        for proc in reversed(children):
            if proc.poll() is None:
                proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    if sys.argv[1:] == ["--child"]:
        sys.exit(fixture_player())
    if len(sys.argv) < 2 or sys.argv[1] != "--private":
        path = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/riff").resolve()
        if not path.is_file():
            sys.exit(f"Build Riff first. Missing executable {path}")
        os.execvp("xvfb-run", ["xvfb-run", "-a", "dbus-run-session", "--", sys.executable,
                              __file__, "--private", str(path)])
    with tempfile.TemporaryDirectory(prefix="riff-output-") as directory:
        run(Path(sys.argv[2]), Path(directory))
