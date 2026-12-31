#!/usr/bin/env python3
"""Exercise Riff packages in a temporary directory on their native OS."""
import argparse
import filecmp
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

if __package__:
    from . import package
else:
    import package


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def output(*args, env=None):
    return subprocess.check_output(args, env=env, text=True, timeout=60).strip()


def check_programs(folder, version, repo, env):
    exe = ".exe" if os.name == "nt" else ""
    main, helper = package.binaries(folder, exe)
    for binary in (main, helper):
        require(binary.is_file() and not binary.is_symlink(), f"Missing installed {binary}")
    actual = output(main, "--version", env=env)
    if os.name == "nt":
        # A GUI application may have no stdout. Read both VERSIONINFO resources as well.
        for binary in (main, helper):
            value = output("powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
                           "(Get-Item -LiteralPath $env:RIFF_BINARY).VersionInfo.FileVersion",
                           env={**env, "RIFF_BINARY": str(binary)})
            require(value in (version, version + ".0"), f"{binary}: unexpected version {value}")
    if actual or os.name != "nt":
        source = re.escape(repo) if repo else r"[^()\r\n]+"
        require(re.fullmatch(rf"Riff {re.escape(version)} \({source}\)", actual),
                f"{main}: unexpected version or repository {actual!r}")
    # EOF on the helper's real control channel exercises the dynamic loader
    # without starting WebKit, WebView2 or a user's own Riff profile.
    result = subprocess.run([helper, "--child"], input="", capture_output=True,
                            env=env, timeout=20, text=True)
    require(result.returncode == 1 and "missing player configuration" in result.stderr,
            f"{helper}: unexpected response {result.returncode} {result.stderr!r}")
    if sys.platform == "linux":
        # Published 0.1.x packages without Riff Link open the GUI on an
        # unknown command. The new package must always export the extension.
        if version != package.RELEASE and "--export-link" not in output(main, "--help", env=env):
            return
        exported = Path(output(main, "--export-link", env=env))
        require(exported == Path(env["XDG_DATA_HOME"]) / "riff/Riff Link", "Unexpected export path")
        for name in ("service.js", "ready.js", "player.js", "pair.js", "pair.html"):
            require((exported / name).is_file(), f"Missing Riff Link file {name}")
        manifest = json.loads((exported / "manifest.json").read_text("utf-8"))
        require(manifest["version"] == version, "Riff Link and Riff versions differ")


def legacy_dpkg(work, root, previous):
    """Run 0.1.x desktop cache hooks inside dpkg's disposable installation root."""
    if previous is None:
        return []
    control = work / "previous-control"
    output("dpkg-deb", "--control", previous, control)
    if not any((control / hook).exists() for hook in ("preinst", "postinst", "prerm", "postrm")):
        return []
    # Keep the host desktop database read-only. dpkg needs a shell and the
    # dynamic loader in its chroot even for a non-root installation test.
    command = ["bwrap", "--unshare-all", "--uid", "0", "--gid", "0", "--cap-add", "CAP_SYS_CHROOT",
               "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--bind", work, work]
    for path in ("/bin/sh", "/lib", "/lib64", "/usr/bin/update-desktop-database"):
        if Path(path).exists():
            command.extend(["--ro-bind", path, root / path.lstrip("/")])
    return command


def linux(work, dist, previous, repo):
    home = work / "home"
    env = dict(os.environ, HOME=str(home), PATH=os.environ["PATH"] + ":/usr/sbin:/sbin",
               XDG_DATA_HOME=str(home / "data"),
               XDG_CONFIG_HOME=str(home / "config"), XDG_CACHE_HOME=str(home / "cache"))
    user_files = [home / "config/riff/settings.json", home / "data/riff/music.json"]
    for path in user_files:
        path.parent.mkdir(parents=True)
        path.write_text('{"keep":true}', "utf-8")
    root = work / "root"
    db = root / "var/lib/dpkg"
    root.mkdir()
    for name in ("info", "updates", "triggers"):
        (db / name).mkdir(parents=True)
    (db / "status").touch()
    # The disposable database starts empty. Check actual library loading by
    # running both installed binaries, rather than installing system packages.
    dpkg = [*legacy_dpkg(work, root, previous), "dpkg", f"--instdir={root}", f"--admindir={db}",
            f"--log={work / 'dpkg.log'}", "--force-not-root,depends"]
    programs = root / "usr/lib/riff"
    for package_path in [previous, dist / f"Riff_{package.RELEASE}_amd64.deb"]:
        if package_path is None:
            continue
        version = output("dpkg-deb", "-f", package_path, "Version")
        require(output("dpkg-deb", "-f", package_path, "Package") == "riff", "Unexpected package")
        require(package_path == previous or version == package.RELEASE, "Unexpected .deb version")
        if package_path == previous:
            output("dpkg", "--compare-versions", version, "lt", package.RELEASE)
        installed = subprocess.run([*dpkg, "--install", package_path], env=env, text=True,
                                   capture_output=True, timeout=90)
        require(installed.returncode == 0, installed.stderr)
        status = output("dpkg-query", f"--admindir={db}", "-W",
                        "-f=${Status} ${Version} ${Architecture}", "riff")
        require(status == f"install ok installed {version} amd64", f"dpkg reported {status}")
        link = root / "usr/bin/riff"
        require(link.is_symlink() and link.resolve() == programs / "riff", "Broken /usr/bin/riff")
        check_programs(programs, version, None if package_path == previous else repo, env)
        print(f"Installed .deb {version}")
    for path in ("applications/riff.desktop", "icons/hicolor/256x256/apps/riff.png",
                 "icons/hicolor/scalable/apps/riff.svg", "doc/riff/OFL.txt"):
        require((root / "usr/share" / path).is_file(), f"Missing {path}")
    with tarfile.open(dist / f"Riff_{package.RELEASE}_x86_64.tar.gz", "r:gz") as archive:
        archive.extractall(work / "portable", filter="data")
    portable = work / "portable/Riff"
    for binary in package.PROGRAMS:
        require(filecmp.cmp(programs / binary, portable / binary, shallow=False),
                f"{binary} differs between .deb and .tar.gz")
    check_programs(portable, package.RELEASE, repo, env)
    output(*dpkg, "--purge", "riff", env=env)
    require(not programs.exists() and not link.is_symlink(), "Incomplete dpkg purge")
    for path in user_files:
        require(path.read_text("utf-8") == '{"keep":true}', f"User file changed: {path}")


def macos(work, dist, previous, repo):
    machine = platform.machine()
    arch = {"arm64": "arm64", "x86_64": "x64"}[machine]
    mount, app = work / "volume", work / "Riff.app"
    mount.mkdir()
    for image in [previous, dist / f"Riff_{package.RELEASE}_{arch}.dmg"]:
        if image is None:
            continue
        output("hdiutil", "verify", image)
        output("hdiutil", "attach", image, "-readonly", "-nobrowse", "-mountpoint", mount)
        try:
            require(os.readlink(mount / "Applications") == "/Applications", "Bad Applications link")
            if app.exists():
                shutil.rmtree(app)
            output("ditto", mount / "Riff.app", app)
        finally:
            package.disk_image("detach", mount)
        output("codesign", "--verify", "--strict", "--deep", app)
        info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
        version = info["CFBundleShortVersionString"]
        require(image == previous or version == package.RELEASE, "Unexpected app version")
        programs = app / "Contents/MacOS"
        for binary in package.binaries(programs):
            output("lipo", binary, "-verify_arch", machine)
        check_programs(programs, version, None if image == previous else repo, os.environ)
    package.check_mac_linkage(programs)
    require(info["LSMinimumSystemVersion"] == package.MACOS_MINIMUM, "Deployment target mismatch")
    shutil.rmtree(app)


def nsis(executable, switch, folder):
    # NSIS parses the final /D= and _?= arguments literally, including spaces.
    return f'"{executable}" /S {switch}={folder}'


def windows(work, dist, previous, repo):
    import ctypes
    import winreg

    key = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Riff"

    def registration():
        try:
            return winreg.OpenKey(winreg.HKEY_CURRENT_USER, key, 0,
                                  winreg.KEY_READ | winreg.KEY_WOW64_64KEY)
        except FileNotFoundError:
            return None

    def protocol_command():
        try:
            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Classes\deezer\shell\open\command",
                                0, winreg.KEY_READ | winreg.KEY_WOW64_64KEY) as command:
                return winreg.QueryValueEx(command, "")[0]
        except FileNotFoundError:
            return None

    path = ctypes.create_unicode_buffer(260)
    require(ctypes.windll.shell32.SHGetFolderPathW(None, 2, None, 0, path) == 0,
            "Cannot locate Start Menu programs")
    shortcut = Path(path.value) / "Riff.lnk"
    require(registration() is None and not shortcut.exists(),
            "Use a clean Windows account for the installer test. Riff is already registered.")
    original_handler = protocol_command()
    require(previous is None or original_handler is None,
            "The previous installer may overwrite an existing Deezer protocol handler.")
    folder = work / "Riff Desktop"
    uninstall = folder / "Uninstall.exe"
    try:
        for setup in [previous, dist / f"Riff_{package.RELEASE}_x64_Setup.exe"]:
            if setup is None:
                continue
            subprocess.run(nsis(setup, "/D", folder), check=True, timeout=120)
            require(uninstall.is_file() and shortcut.is_file(), "Missing uninstaller or shortcut")
            with registration() as entry:
                version = winreg.QueryValueEx(entry, "DisplayVersion")[0]
                if setup != previous:
                    require(version == package.RELEASE, "Wrong registry version")
                    require(protocol_command() == original_handler, "Unexpected Deezer protocol handler")
                    for name, value in (("InstallLocation", str(folder)),
                                        ("QuietUninstallString", f'"{uninstall}" /S')):
                        require(winreg.QueryValueEx(entry, name)[0] == value, f"Bad {name}")
            check_programs(folder, version, None if setup == previous else repo, os.environ)
    finally:
        if uninstall.is_file():
            copy = work / "Remove Riff.exe"
            shutil.copy2(uninstall, copy)
            subprocess.run(nsis(copy, "_?", folder), check=True, timeout=120)
    require(not folder.exists() and registration() is None and not shortcut.exists()
            and protocol_command() == original_handler,
            "Incomplete Windows uninstall")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=("linux", "macos", "windows"))
    parser.add_argument("--output", type=Path, default=package.ROOT / "dist")
    parser.add_argument("--previous", type=Path, help="Older .deb, .dmg or .exe to install first")
    parser.add_argument("--repo", help="Expected compiled GitHub owner/repository")
    args = parser.parse_args()
    system, test = {"linux": ("linux", linux), "macos": ("darwin", macos),
                    "windows": ("win32", windows)}[args.platform]
    require(sys.platform == system, f"Run the {args.platform} installer on its native OS")
    with tempfile.TemporaryDirectory(prefix="riff-install-") as directory:
        test(Path(directory).resolve(), args.output.resolve(),
             args.previous.resolve() if args.previous else None, args.repo)
    print(f"Riff {package.RELEASE} installation and removal passed on {args.platform}")


if __name__ == "__main__":
    main()
