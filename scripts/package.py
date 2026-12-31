#!/usr/bin/env python3
"""Build a native Riff installer from existing release binaries (Python 3.11+)."""
import argparse
import hashlib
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
import time
import tomllib

ROOT = Path(__file__).resolve().parents[1]
ASSETS = ROOT / "packaging"
LICENSE = ROOT / "ui/fonts/OFL.txt"
RELEASE = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["workspace"]["package"]["version"]
MACOS_MINIMUM = os.environ.get("MACOSX_DEPLOYMENT_TARGET", "12.0")
PROGRAMS = ("riff", "riff-player")
FILES = ("amd64.deb", "x86_64.tar.gz", "x64_Setup.exe", "arm64.dmg", "x64.dmg")


def run(*args, **kwargs):
    subprocess.run([str(x) for x in args], check=True, **kwargs)


def disk_image(operation, *args):
    """Spotlight can briefly hold a new image or its mount busy."""
    for delay in (0, 1, 2):
        if delay:
            time.sleep(delay)
        result = subprocess.run(["hdiutil", operation, *args], env={**os.environ, "LC_ALL": "C"},
                                stderr=subprocess.PIPE, text=True, timeout=120)
        if result.returncode == 0:
            return
        if "busy" not in result.stderr.lower():
            break
    raise RuntimeError(f"hdiutil {operation}: {result.stderr.strip()}")


def copy(source, destination, mode=0o644):
    destination.parent.mkdir(exist_ok=True, parents=True)
    shutil.copyfile(source, destination)
    destination.chmod(mode)


def binaries(bindir, extension=""):
    return [bindir / (name + extension) for name in PROGRAMS]


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def glibc_version(paths):
    versions = []
    for path in paths:
        symbols = subprocess.check_output(["objdump", "-T", path], text=True)
        versions += [tuple(map(int, x.split("."))) for x in re.findall(r"GLIBC_(\d+(?:\.\d+)+)", symbols)]
    if not versions:
        raise SystemExit("Could not determine linked GLIBC version")
    return ".".join(map(str, max(versions)))


def linux(bindir, output, stage):
    # Use the actual linked glibc requirement, including local non-CI builds.
    libc = glibc_version(binaries(bindir))
    source = ASSETS / "linux"
    for path in binaries(bindir):
        copy(path, stage / "usr/lib/riff" / path.name, 0o755)
    (stage / "usr/bin").mkdir(parents=True)
    (stage / "usr/bin/riff").symlink_to("../lib/riff/riff")
    copy(source / "riff.desktop", stage / "usr/share/applications/riff.desktop")
    copy(source / "riff.png", stage / "usr/share/icons/hicolor/256x256/apps/riff.png")
    copy(ROOT / "ui/assets/riff.svg", stage / "usr/share/icons/hicolor/scalable/apps/riff.svg")
    copy(LICENSE, stage / "usr/share/doc/riff/OFL.txt")
    size = sum(p.stat().st_size for p in (stage / "usr").rglob("*") if not p.is_symlink()) // 1024
    (stage / "DEBIAN").mkdir()
    (stage / "DEBIAN/control").write_text(
        f"Package: riff\nVersion: {RELEASE}\nArchitecture: amd64\n"
        "Maintainer: Riff contributors <noreply@users.noreply.github.com>\n"
        "Section: sound\nPriority: optional\n"
        f"Installed-Size: {size}\n"
        f"Depends: libc6 (>= {libc}), libgtk-3-0t64 | libgtk-3-0, libwebkit2gtk-4.1-0 (>= 2.40), "
        "libjavascriptcoregtk-4.1-0, libasound2t64 | libasound2, libx11-6, libxkbcommon0, libfontconfig1, "
        "gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, "
        "gstreamer1.0-libav, xdg-utils, bubblewrap, xdg-dbus-proxy\n"
        "Description: Lightweight unofficial Deezer desktop player\n"
        " Native mini player with FLAC diagnostics, MPRIS, tray and release notifications.\n",
        encoding="utf-8",
    )
    deb = output / f"Riff_{RELEASE}_amd64.deb"
    run("dpkg-deb", "--root-owner-group", "-Zxz", "-z5", "--build", stage, deb,
        env={**os.environ, "DPKG_DEB_THREADS_MAX": "2"})
    run("dpkg-deb", "--info", deb)
    tar = output / f"Riff_{RELEASE}_x86_64.tar.gz"
    with tarfile.open(tar, "w:gz", compresslevel=7) as package:
        for path in binaries(bindir) + [source / "riff.desktop", source / "riff.png", LICENSE]:
            info = package.gettarinfo(str(path), arcname="Riff/" + path.name)
            info.uid = info.gid = 0
            info.uname = info.gname = "root"
            info.mode = 0o755 if path.name in PROGRAMS else 0o644
            with path.open("rb") as stream:
                package.addfile(info, stream)
    return [deb, tar]


def windows(bindir, output, stage):
    compiler = shutil.which("makensis") or r"C:\Program Files (x86)\NSIS\makensis.exe"
    setup = output / f"Riff_{RELEASE}_x64_Setup.exe"
    params = {"OUTFILE": setup, "VERSION": RELEASE, "ICONFILE": ASSETS / "windows/riff.ico",
              "BINDIR": stage, "FONTLICENSE": LICENSE}
    for path in binaries(bindir, ".exe"):
        copy(path, stage / path.name)
    # The MSVC build uses a static loader. The optional MinGW build must
    # distribute the corresponding WebView2 loader next to riff-player.exe.
    if "windows-gnu" in str(bindir):
        dlls = list(bindir.glob("build/webview2-com-sys-*/out/x64/WebView2Loader.dll"))
        dlls += list(bindir.glob("build/webview2-com-sys/*/out/x64/WebView2Loader.dll"))
        if not dlls:
            raise SystemExit("Missing WebView2Loader.dll from webview2-com-sys")
        copy(dlls[0], stage / "WebView2Loader.dll")
        params["WITH_LOADER"] = 1
        imports = "".join(subprocess.check_output(
            ["x86_64-w64-mingw32-objdump", "-p", path], text=True, errors="replace"
        ) for path in binaries(bindir, ".exe"))
        if "libwinpthread-1.dll" in imports.lower():
            dll = subprocess.check_output(
                ["x86_64-w64-mingw32-gcc", "-print-file-name=libwinpthread-1.dll"],
                text=True).strip()
            copy(dll, stage / "libwinpthread-1.dll")
            params["WITH_PTHREAD"] = 1
    flag = "/" if os.name == "nt" else "-"
    run(compiler, f"{flag}INPUTCHARSET", "UTF8", *(f"{flag}D{k}={v}" for k, v in params.items()),
        ASSETS / "windows/riff.nsi")
    return [setup]


def mac_bundle(bindir, stage, arch, lipo="lipo"):
    app = stage / "Riff.app"
    contents = app / "Contents"
    for path in binaries(bindir):
        run(lipo, path, "-verify_arch", "arm64" if arch == "arm64" else "x86_64")
        copy(path, contents / "MacOS" / path.name, 0o755)
    copy(ASSETS / "macos/riff.icns", contents / "Resources/riff.icns")
    copy(LICENSE, contents / "Resources/OFL.txt")
    info = {
        "CFBundleIdentifier": "io.riffdesktop.player",
        "CFBundleName": "Riff",
        "CFBundleDisplayName": "Riff",
        "CFBundleExecutable": "riff",
        "CFBundleIconFile": "riff.icns",
        "CFBundlePackageType": "APPL",
        "CFBundleVersion": RELEASE,
        "CFBundleShortVersionString": RELEASE,
        "NSHighResolutionCapable": True,
        "LSMinimumSystemVersion": MACOS_MINIMUM,
        "LSApplicationCategoryType": "public.app-category.music",
        "CFBundleDevelopmentRegion": "ru",
        "NSHumanReadableCopyright": "Riff contributors",
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    return app


def cross_mac(bindir, output, stage, arch):
    """Local cross-build on Linux. Official CI instead builds on macOS."""
    app = mac_bundle(bindir, stage, arch, os.environ.get("LLVM_LIPO", "llvm-lipo"))
    check_mac_linkage(app / "Contents/MacOS", os.environ.get("LLVM_OTOOL", "llvm-otool"),
                      os.environ.get("LLVM_NM", "llvm-nm"))
    empty_config = stage.parent / "empty.toml"
    empty_config.write_text("", encoding="utf-8")
    run("rcodesign", "sign", "--config-file", empty_config, "--timestamp-url", "none", app)
    # An ad-hoc signature has no CMS certificate. Inspect the CodeDirectory
    # and its resource seals here. The native job runs Apple's codesign check.
    for binary in binaries(app / "Contents/MacOS"):
        info = subprocess.check_output(
            ["rcodesign", "print-signature-info", "--config-file", empty_config, binary],
            text=True,
        )
        if "CodeSignatureFlags(ADHOC)" not in info or "slot: CodeDirectory" not in info:
            raise SystemExit(f"Missing ad-hoc signature on {binary.name}")
        if binary.name == "riff":
            for name in ("Info.plist", "_CodeSignature/CodeResources"):
                digest = sha256(app / "Contents" / name)
                if digest not in info:
                    raise SystemExit(f"Missing bundle seal for {name}")
    image = stage.parent / f"Riff_{RELEASE}_{arch}.dmg"
    # Write a real HFS+ volume with the same UDZO format as the native build.
    run("dmgr", "create", "-o", image, "-V", "Riff", "--format", "UDZO", "--fs", "hfs+",
        "--applications-link", "--owner", "0:80", "--window-size", "540,290", "--icon-size", "96",
        "--position", "Riff.app=135,124", "--position", "Applications=405,124", app)
    run("dmgr", "verify", image)
    unpacked = stage.parent / "check"
    run("dmgr", "extract", image, unpacked)
    check_extracted_bundle(app, unpacked)
    return [Path(shutil.move(image, output / image.name))]


def check_extracted_bundle(app, unpacked):
    if os.readlink(unpacked / "Applications") != "/Applications":
        raise SystemExit("Incorrect Applications link in DMG")
    for source in app.rglob("*"):
        if source.is_file():
            path = unpacked / source.relative_to(app.parent)
            if path.is_symlink() or not path.is_file() or sha256(source) != sha256(path):
                raise SystemExit(f"DMG verification failed for {source.name}")
            if (source.stat().st_mode ^ path.stat().st_mode) & 0o111:
                raise SystemExit(f"DMG changed executable permissions for {source.name}")


def check_mac_linkage(programs, otool="otool", nm="nm"):
    main, helper = binaries(programs)
    for binary, frameworks in [(main, ("CoreAudio", "AudioToolbox", "MediaPlayer")), (helper, ("WebKit",))]:
        linked = subprocess.check_output([otool, "-L", binary], text=True)
        for framework in frameworks:
            if f"/{framework}.framework/" not in linked:
                raise SystemExit(f"Missing {framework} in {binary}")
        imports = subprocess.check_output([nm, "-u", binary], text=True)
        if "ProcessTap" in imports or "CATapDescription" in imports:
            raise SystemExit(f"Unexpected macOS 14.2 capture dependencies in {binary}")


def macos(bindir, output, stage, arch):
    app = mac_bundle(bindir, stage, arch)
    contents = app / "Contents"
    run("plutil", "-lint", contents / "Info.plist")
    identity = os.getenv("MACOS_SIGN_IDENTITY") or "-"
    flags = ["--options", "runtime", "--timestamp"] if identity != "-" else []
    for target in [contents / "MacOS/riff-player", app]:
        run("codesign", "--force", *flags, "--sign", identity, target)
    run("codesign", "--verify", "--deep", "--strict", app)
    (stage / "Applications").symlink_to("/Applications", target_is_directory=True)
    image = output / f"Riff_{RELEASE}_{arch}.dmg"
    disk_image("create", "-ov", "-format", "UDZO", "-fs", "HFS+", "-volname", "Riff",
               "-srcfolder", stage, image)
    run("hdiutil", "verify", image)
    profile = os.getenv("MACOS_NOTARY_PROFILE")
    if identity != "-" and profile:
        run("xcrun", "notarytool", "submit", image, "--keychain-profile", profile, "--wait")
        run("xcrun", "stapler", "staple", image)
        run("xcrun", "stapler", "validate", image)
    return [image]


def checksums(output):
    files = sorted(output / f"Riff_{RELEASE}_{suffix}" for suffix in FILES)
    if {p.name for p in files} != {p.name for p in output.iterdir() if p.name != "SHA256SUMS"}:
        raise SystemExit("Incomplete or unexpected release assets")
    lines = []
    for path in files:
        if path.is_symlink() or not path.is_file() or path.stat().st_size < 100_000:
            raise SystemExit(f"Invalid release asset {path.name}")
        lines.append(f"{sha256(path)}  {path.name}\n")
    (output / "SHA256SUMS").write_text("".join(lines), encoding="utf-8", newline="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=["linux", "windows", "macos", "checksums", "version"])
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    parser.add_argument("--output", type=Path, default=ROOT / "dist")
    parser.add_argument("--cross-mac", choices=["arm64", "x64"],
                        help="Package cross-built Mach-O executables on Linux")
    args = parser.parse_args()
    if args.platform == "version":
        print(RELEASE)
        return
    if not re.fullmatch(r"(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)", RELEASE):
        raise SystemExit("Use a stable numeric version X.Y.Z")
    if any(int(part) > 65535 for part in RELEASE.split(".")):
        raise SystemExit("Windows version components must not exceed 65535")
    output = args.output.resolve()
    output.mkdir(exist_ok=True, parents=True)
    if args.platform == "checksums":
        return checksums(output)
    machine = platform.machine().lower()
    if machine not in ("amd64", "x86_64") and args.platform != "macos":
        raise SystemExit("This package expects an x86-64 build")
    bindir = args.bin_dir.resolve()
    with tempfile.TemporaryDirectory(prefix="riff-package-") as work:
        stage = Path(work) / "volume"
        stage.mkdir(mode=0o755)
        if args.platform == "macos" and args.cross_mac and sys.platform == "linux":
            files = cross_mac(bindir, output, stage, args.cross_mac)
        elif args.platform == "macos":
            if sys.platform != "darwin" or machine not in ("arm64", "x86_64"):
                raise SystemExit("Make the DMG on an Intel or Apple Silicon Mac")
            files = macos(bindir, output, stage, "arm64" if machine == "arm64" else "x64")
        elif args.platform == "windows":
            files = windows(bindir, output, stage)
        else:
            files = linux(bindir, output, stage)
    for path in files:
        print(f"Built {path.name} ({path.stat().st_size / 2**20:.1f} MiB)")


if __name__ == "__main__":
    main()
