#!/usr/bin/python3
"""Автономный нагрузочный тест оболочки Riff (Linux, без сети, Deezer и звука).

Копия riff запускается в отдельных Xvfb, D-Bus и HOME. Вместо riff-player рядом с
копией лежит этот же файл: он передаёт кадры протокола между riff и тестом.

  scripts/memory_stress.py                  10 000 Snapshot, 500 циклов окон
  scripts/memory_stress.py --quick          короткая проверка
  scripts/memory_stress.py --release        target/release/riff (или --binary ПУТЬ)

Цикл: мини-плеер -> полное окно -> скрыть в трей -> открыть из трея. Нужны python3-gi
с Gdk 3, xvfb-run, dbus-run-session. Код выхода: 0 норма, 1 провал, 2 нет окружения.
"""
import argparse, collections, hashlib, importlib.util, json, os, select, shutil, signal, socket
import statistics, subprocess, sys, tempfile, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PROGRESS_BARS = {"graphite": (18, 101, 384), "covers": (18, 376, 284), "spotify": (18, 103, 424)}
MPRIS, SNI = "org.mpris.MediaPlayer2", "org.kde.StatusNotifierItem"
BUS_CONFIG = """<busconfig><type>session</type><listen>unix:dir={}</listen><policy context="default">
<allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy></busconfig>"""
WATCHER = """<node><interface name="org.kde.StatusNotifierWatcher">
<method name="RegisterStatusNotifierItem"><arg type="s" direction="in"/></method>
<property name="IsStatusNotifierHostRegistered" type="b" access="read"/>
<property name="ProtocolVersion" type="i" access="read"/></interface></node>"""


class Failure(Exception):
    """Нарушено ожидание теста."""


def fake_player():
    """riff --stdin--> сокет теста --stdout--> riff. Выход только по Quit или EOF."""
    peer = socket.socket(socket.AF_UNIX)
    peer.connect(os.environ["RIFF_STRESS_SOCKET"])
    tail, sources = b"", [0, peer]
    while True:
        ready = select.select(sources, [], [])[0]
        if 0 in ready:
            data = os.read(0, 65536)
            peer.sendall(data)
            *lines, tail = (tail + data).split(b"\n")
            if not data or b'"Quit"' in lines:
                peer.sendall(b'"fake:quit"\n' if data else b'"fake:eof"\n')
                return
        if peer in ready:
            data = peer.recv(65536)
            try:
                while data:
                    data = data[os.write(1, data):]
            except BrokenPipeError:  # riff уже закрывается, ждём Quit
                sources = [0]


class Shell:
    def __init__(self, work, theme):
        import gi
        gi.require_version("Gdk", "3.0")
        from gi.repository import Gdk, Gio, GLib
        x, y, self.width = PROGRESS_BARS[theme]
        self.pixels = lambda: Gdk.pixbuf_get_from_window(
            Gdk.get_default_root_window(), x, y, self.width, 1).get_pixels()
        self.Gio, self.GLib, self.work = Gio, GLib, work
        self.bus, self.context = Gio.bus_get_sync(Gio.BusType.SESSION), GLib.MainContext.default()
        self.item, self.queue, self.tail, self.batches, self.sent, self.last = None, collections.deque(), b"", 0, 0, None
        self.lag = collections.defaultdict(list)
        # Тестовый трей: без него закрытие окна по замыслу завершает Riff.
        self.bus.register_object("/StatusNotifierWatcher", Gio.DBusNodeInfo.new_for_xml(WATCHER).interfaces[0],
                                 self.register, lambda *a: GLib.Variant("b", True) if a[4][0] == "I"
                                 else GLib.Variant("i", 0), None)
        self.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "RequestName",
                  GLib.Variant("(su)", ("org.kde.StatusNotifierWatcher", 0)))
        self.app = None

    def start(self):
        server = socket.socket(socket.AF_UNIX)
        server.bind(os.environ["RIFF_STRESS_SOCKET"])
        server.listen(1)
        server.setblocking(False)
        with open(self.work / "riff.log", "wb") as log:
            self.app = subprocess.Popen([self.work / "bin/riff", "--player"], stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        self.wait("запуск riff-player", lambda: select.select([server], [], [], 0)[0], 30)
        self.peer = server.accept()[0]
        self.peer.settimeout(10)
        self.fake = int.from_bytes(self.peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)[:4], "little")
        server.close()
        self.wait("Launch", self.receive)
        if "geometry" not in self.queue.popleft():
            raise Failure("первый кадр не Launch")
        self.send("Ready", {"Page": {"player": True, "resume": None}})
        self.wait("трей", lambda: self.item)
        self.wait("MPRIS", lambda: self.title() == "Riff" or self.title() == "")

    def register(self, _bus, sender, _path, _iface, _method, _args, reply):
        self.item = sender
        reply.return_value(None)

    def call(self, name, path, iface, method, args=None):
        return self.bus.call_sync(name, path, iface, method, args, None, self.Gio.DBusCallFlags.NONE, 5000, None).unpack()

    def prop(self, name, path, iface, key):
        try:
            return self.call(name, path, "org.freedesktop.DBus.Properties", "Get", self.GLib.Variant("(ss)", (iface, key)))[0]
        except self.GLib.Error:
            return None

    def title(self):
        data = self.prop(MPRIS + ".riff", "/org/mpris/MediaPlayer2", MPRIS + ".Player", "Metadata")
        return None if data is None else data.get("xesam:title", "")

    def tooltip(self):
        return (self.prop(self.item, "/StatusNotifierItem", SNI, "ToolTip") or [0, 0, ""])[2]

    def receive(self):
        if select.select([self.peer], [], [], 0)[0]:
            *lines, self.tail = (self.tail + self.peer.recv(65536)).split(b"\n")
            self.queue.extend(json.loads(line) for line in lines)
        return bool(self.queue)

    def wait(self, what, check, timeout=10):
        start = time.monotonic()
        while True:
            while self.context.iteration(False):
                pass
            if check():
                return (time.monotonic() - start) * 1000
            if self.app.poll() is not None:
                raise Failure(f"riff завершился с кодом {self.app.returncode}, ожидалось: {what}")
            if time.monotonic() - start > timeout:
                raise Failure(f"нет подтверждения за {timeout} с: {what}")
            time.sleep(0.001)

    def send(self, *events):
        self.peer.sendall(b"".join(json.dumps(e, ensure_ascii=False).encode() + b"\n" for e in events))

    def expect(self, command):
        self.wait(f"команда {command}", self.receive)
        if (got := self.queue.popleft()) != command:
            raise Failure(f"ожидалась команда {command}, получена {got}")

    def tracks(self, count):
        self.batches += 1
        for i in range(count):
            self.sent += 1
            width = 20 + self.batches * 7 % (self.width - 44) if i == count - 1 else 0
            title = f"Трек {self.sent:05d} " + "Дальний свет Northern Line "[: self.sent % 27]
            self.last = (title.strip(), f"Исполнитель {self.sent % 977}", width)
            yield {"Snapshot": {"state": "playing", "title": title, "artist": self.last[1], "album": f"Альбом {self.sent // 12}",
                                "cover": None, "position": width * 1000, "duration": self.width * 1000, "volume": 40 + self.sent % 50,
                                "favorite": self.sent % 2 == 0, "seekable": True, "format": "flac", "blocked": False}}

    def bar(self):
        """Пиксели чистого цвета в полосе прогресса на экране; None, если мини-окна нет (фон Xvfb чёрный)."""
        row = self.pixels()  # без оконного менеджера окно стоит в точке 0, 0
        # Проверяем длину сплошной заливки, а не конкретный цвет выбранной темы.
        foreground, background = row[15:18], row[-18:-15]
        if not any(row):
            return None
        if foreground == background:
            return 0
        return sum(row[i:i + 3] == foreground for i in range(0, self.width * 3, 3))

    def painted(self):
        return -3 <= (self.bar() or -9) - self.last[2] <= 0  # скруглённые края сглажены

    def batch(self, count, press):
        start = time.monotonic()
        self.send(*self.tracks(count))
        if press:  # системная кнопка во время обработки пачки
            pressed = time.monotonic()
            self.call(MPRIS + ".riff", "/org/mpris/MediaPlayer2", MPRIS + ".Player", "PlayPause")
            self.expect({"Control": "toggle"})
            self.lag["кнопка под нагрузкой"].append((time.monotonic() - pressed) * 1000)
        title, artist, width = self.last
        self.wait(f"отрисовка полосы {width} px", self.painted)
        self.lag["пачка до пикселей"].append((time.monotonic() - start) * 1000)
        self.wait("подсказка трея", lambda: self.tooltip() == f"{artist} — {title}")
        self.wait("MPRIS", lambda: self.title() == title)

    def mini(self, show):
        self.send("Mini")
        self.expect("Hide" if show else "Show")
        self.wait("мини-окно " + ("нарисовано" if show else "скрыто"),
                  self.painted if show and self.last else lambda: (self.bar() is not None) == show)

    def cycle(self):
        start = time.monotonic()
        self.mini(True)
        self.mini(False)
        self.send("Close")
        self.expect("Hide")
        self.call(self.item, "/StatusNotifierItem", SNI, "Activate", self.GLib.Variant("(ii)", (0, 0)))
        self.expect("Show")
        self.lag["цикл окон"].append((time.monotonic() - start) * 1000)

    def measure(self, settle):
        """Медиана пяти замеров в одном и том же состоянии: мини скрыт, очереди пусты."""
        time.sleep(settle)
        proc, rows = Path(f"/proc/{self.app.pid}"), []
        for _ in range(5):
            raw = dict(line.split()[:2] for line in (proc / "smaps_rollup").read_text().splitlines()[1:])
            kb = lambda *keys: sum(int(raw.get(k + ":", 0)) for k in keys)
            links = []
            for fd in (proc / "fd").iterdir():
                try:
                    links.append(os.readlink(fd))
                except FileNotFoundError:
                    pass
            rows.append({"pss": kb("Pss"), "uss": kb("Private_Clean", "Private_Dirty", "Private_Hugetlb"),
                         "swap": kb("SwapPss"), "fd": len(links), "threads": len(list((proc / "task").iterdir()))})
            time.sleep(0.08)
        inet = {line.split()[9] for name in ("tcp", "tcp6", "udp", "udp6")
                for line in (proc / "net" / name).read_text().splitlines()[1:]}
        if any(link[8:-1] in inet for link in links if link.startswith("socket:")):
            raise Failure("riff открыл сетевой сокет")
        row = {k: statistics.median(r[k] for r in rows) for k in ("pss", "uss", "swap")}
        row |= {k: min(r[k] for r in rows) for k in ("fd", "threads")}
        return row | {"uss_swap": row["uss"] + row["swap"], "pss_swap": row["pss"] + row["swap"]}

    def finish(self, batch):
        """Штатный выход при непустой очереди и открытом мини-окне."""
        self.mini(True)
        start = time.monotonic()
        self.send(*self.tracks(batch), "Exit")
        try:
            code = self.app.wait(10)
        except subprocess.TimeoutExpired:
            raise Failure("riff не завершился за 10 с") from None
        elapsed = (time.monotonic() - start) * 1000
        try:
            while data := self.peer.recv(65536):
                self.tail += data
        except (ConnectionResetError, TimeoutError):
            pass
        self.queue.extend(json.loads(line) for line in self.tail.splitlines())
        if code != 0 or list(self.queue) != ["Quit", "fake:quit"] or Path(f"/proc/{self.fake}").exists():
            raise Failure(f"нештатный выход: код {code}, кадры {list(self.queue)}")
        return elapsed

    def abort(self):
        """Уборка после провала; после штатного выхода ничего не делает."""
        if self.app and self.app.poll() is None:
            self.app.terminate()
            try:
                self.app.wait(5)
            except subprocess.TimeoutExpired:
                self.app.kill()
                self.app.wait()


def slope(values):
    """Тейл-Сен: медиана наклонов всех пар, устойчива к одиночным скачкам."""
    return statistics.median((b - a) / (j - i) for i, a in enumerate(values) for j, b in enumerate(values) if j > i)


def run(opt, shell):
    # Равномерно делим работу по сериям, остаток получают первые серии.
    share = lambda total, i: total // opt.series + (i < total % opt.series)
    print("серия        |  PSS МиБ  USS МиБ  Swap МиБ |  fd потоки", flush=True)
    rows = []

    def record(name):
        row = shell.measure(opt.settle) | {"phase": name}
        rows.append(row)
        print(f"{name:<12} | {row['pss'] / 1024:8.2f} {row['uss'] / 1024:8.2f} {row['swap'] / 1024:9.2f} | "
              f"{row['fd']:3d} {row['threads']:6d}", flush=True)

    record("старт")
    for i in range(opt.series):
        left, press = share(opt.events, i), True
        shell.mini(True)
        while left:
            shell.batch(min(left, opt.batch), press)
            left, press = left - min(left, opt.batch), False
        shell.mini(False)
        record(f"{i + 1} события")
        for _ in range(share(opt.cycles, i)):
            shell.cycle()
        record(f"{i + 1} окна")
    sent = shell.sent
    time.sleep(opt.idle)
    record("покой")
    leave = shell.finish(opt.batch)

    ends, problems, trends = rows[2:-1:2], [], {}
    warm = ends[opt.warmup - 1:]  # прогрев: первые серии наполняют кэши глифов и арены malloc
    print(f"\nТренд после прогрева (серий {len(warm) - 1}), Тейл-Сен:")
    for key in ("uss", "pss", "swap", "uss_swap", "pss_swap"):
        values = [r[key] for r in warm]
        t = trends[key] = {"kib_per_series": slope(values), "late_kib_per_series": slope(values[(len(values) - 1) // 2:]),
                           "delta_kib": values[-1] - values[0], "delta_from_start_kib": ends[-1][key] - rows[0][key]}
        print(f"  {key.upper():<9} {t['kib_per_series']:+8.1f} КиБ/серия, вторая половина {t['late_kib_per_series']:+8.1f}; "
              f"изменение {t['delta_kib']:+7.0f} КиБ, от старта {t['delta_from_start_kib']:+7.0f} КиБ")
        # Одни USS/PSS судить нельзя: вытеснение в swap скрыло бы утечку.
        if key.endswith("_swap") and t["kib_per_series"] * (len(values) - 1) > opt.max_growth_mib * 1024:
            problems.append(f"устойчивый рост {key.upper()} выше {opt.max_growth_mib} МиБ")
    first = 2 * opt.warmup + 1  # замер "события" первой серии после прогрева
    split = {name: sum(rows[j]["uss_swap"] - rows[j - 1]["uss_swap"] for j in range(first + shift, len(rows) - 1, 2))
             for shift, name in enumerate(("события", "окна"))}
    print("  вклад в USS_SWAP: " + ", ".join(f"{k} {v:+.0f} КиБ" for k, v in split.items()))
    for key, name in (("fd", "дескрипторы"), ("threads", "потоки")):
        values = [r[key] for r in warm]
        print(f"  {name}: {values[0]} -> {values[-1]}, максимум {max(values)}")
        if min(values[-2:]) > values[0]:
            problems.append(f"растут {name}")
    lag = {k: {"n": len(v), "p50": statistics.median(v), "p95": sorted(v)[int(len(v) * 0.95)], "max": max(v)}
           for k, v in shell.lag.items()}
    for name, v in lag.items():
        print(f"  {name}: n={v['n']}, p50 {v['p50']:.1f}, p95 {v['p95']:.1f}, макс. {v['max']:.1f} мс")
    print(f"  выход под нагрузкой: код 0, Quit получен, {leave:.0f} мс")
    print(f"Подтверждено: {sent} событий, {len(shell.lag['цикл окон'])} циклов.")
    print("ИТОГ: " + ("ПРОВАЛ: " + "; ".join(problems) if problems else "НОРМА"), flush=True)
    if opt.json:
        Path(opt.json).write_text(json.dumps({"options": vars(opt), "samples": rows, "trends": trends, "split_kib": split,
                                              "latency_ms": lag, "exit_ms": leave, "problems": problems},
                                             ensure_ascii=False, indent=1))
    return 1 if problems else 0


def outer(opt):
    """Временные каталоги, чистое окружение и копия бинарника; оригинал только читается."""
    missing = [tool for tool in ("xvfb-run", "dbus-run-session") if not shutil.which(tool)]
    missing += [] if importlib.util.find_spec("gi") else ["python3-gi"]
    missing += [] if opt.binary.is_file() else [str(opt.binary)]
    if missing:
        print("Не найдено: " + ", ".join(missing), file=sys.stderr)
        return 2
    work = Path(tempfile.mkdtemp(prefix="riff-stress-", dir=opt.tmp))
    env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH") if k in os.environ}
    env |= {"LANG": "C.UTF-8", "GIO_USE_VFS": "local", "RIFF_STRESS_SOCKET": str(work / "ctl")}
    for key, name in (("HOME", "home"), ("TMPDIR", "tmp"), ("XDG_RUNTIME_DIR", "run"), ("XDG_CONFIG_HOME", "config"),
                      ("XDG_CACHE_HOME", "cache"), ("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state")):
        (work / name).mkdir(mode=0o700)
        env[key] = str(work / name)
    try:
        (work / "bin").mkdir()
        (work / "config/riff").mkdir()
        # Проверка обновлений выключена, чтобы release-сборка не обращалась к GitHub.
        (work / "config/riff/settings.json").write_text(json.dumps({
            "returning": True, "check_updates": False, "theme": opt.theme}))
        (work / "bus.conf").write_text(BUS_CONFIG.format(work / "run"))  # без автозапуска служб
        shutil.copy2(opt.binary, work / "bin/riff")
        helper = work / "bin/riff-player"
        helper.write_text(f"#!{sys.executable} -I\n" + Path(__file__).read_text().split("\n", 1)[1])
        helper.chmod(0o755)
        digest = hashlib.sha256((work / "bin/riff").read_bytes()).hexdigest()[:16]
        print(f"{opt.binary} sha256 {digest}\nсобытий {opt.events}, циклов {opt.cycles}, серий {opt.series} "
              f"(прогрев {opt.warmup}), пачка {opt.batch}, предел роста {opt.max_growth_mib} МиБ", flush=True)
        # Своя группа: Ctrl+C приходит один раз и весь стенд закрывается через SIGTERM.
        job = subprocess.Popen(["xvfb-run", "-a", "-s", "-screen 0 1280x800x24 -nolisten tcp", "dbus-run-session",
                                f"--config-file={work / 'bus.conf'}", "--", sys.executable, "-I", __file__,
                                *sys.argv[1:], "--inner", str(work)], env=env, start_new_session=True)
        try:
            return job.wait(opt.timeout)
        except (KeyboardInterrupt, subprocess.TimeoutExpired) as error:
            print(f"Прервано: {type(error).__name__}", file=sys.stderr)
            os.killpg(job.pid, signal.SIGTERM)
            job.wait(15)
            return 1
    finally:
        if opt.keep:
            print(f"Каталог сохранён: {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)


def main():
    if sys.argv[1:] == ["--child"]:
        return fake_player()
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--binary", type=Path, help="проверяемый riff (по умолчанию target/debug/riff)")
    p.add_argument("--json", type=os.path.abspath, help="сохранить все замеры")
    p.add_argument("--tmp", type=os.path.abspath, help="где создать временный каталог (лучше диск, а не tmpfs)")
    p.add_argument("--inner", type=Path, help=argparse.SUPPRESS)
    for name, text in (("release", "взять target/release/riff"), ("quick", "1000 событий, 50 циклов, 5 серий"),
                       ("keep", "не удалять временный каталог")):
        p.add_argument("--" + name, action="store_true", help=text)
    for name, kind, default, text in (
            ("events", int, None, "всего Snapshot"), ("cycles", int, None, "всего циклов окон"), ("series", int, None, "серий"),
            ("warmup", int, 2, "серий прогрева до расчёта тренда"), ("batch", int, 20, "кадров без подтверждения, до 40"),
            ("settle", float, 0.6, "пауза перед замером, с"), ("idle", float, 5, "покой после нагрузки, с"),
            ("max-growth-mib", float, 2.0, "предел роста за все серии"), ("timeout", float, 1800, "общий предел, с")):
        p.add_argument("--" + name, type=kind, default=default, help=text)
    p.add_argument("--theme", choices=PROGRESS_BARS, default="graphite")
    opt = p.parse_args()
    for key, full, quick in (("events", 10_000, 1000), ("cycles", 500, 50), ("series", 10, 5)):
        if getattr(opt, key) is None:
            setattr(opt, key, quick if opt.quick else full)
    opt.binary = (opt.binary or ROOT / "target" / ("release" if opt.release else "debug") / "riff").resolve()
    if not (1 <= opt.batch <= 40 and 1 <= opt.warmup <= opt.series - 2 and min(opt.events, opt.cycles) >= opt.series):
        p.error("нужно: batch 1..40 (очередь riff 48), warmup от 1 до series-2, events и cycles не меньше series")
    if not opt.inner:
        return outer(opt)
    try:
        work, opt.binary, opt.inner = opt.inner, str(opt.binary), None  # остальное пишется в JSON как есть
        shell = Shell(work, opt.theme)
        try:
            shell.start()
            return run(opt, shell)
        finally:
            shell.abort()
    except (Failure, OSError) as error:
        print(f"ИТОГ: ПРОВАЛ: {error}\n" + (work / "riff.log").read_text(errors="replace")[-2000:], flush=True)
        return 1


if __name__ == "__main__":
    sys.exit(main())
