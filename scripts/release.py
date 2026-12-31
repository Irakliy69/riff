#!/usr/bin/env python3
"""Prepare a stable release locally, or print its notes in the CI workflow."""
import argparse
import json
from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]
NUMERIC = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")


def parse(raw):
    if not NUMERIC.fullmatch(raw) or any(int(part) > 65535 for part in raw.split(".")):
        raise ValueError("Нужна стабильная версия X.Y.Z с компонентами от 0 до 65535")
    return tuple(map(int, raw.split(".")))


def notes(log, version):
    heading = "## " + version + "\n"
    if heading not in log:
        return "Riff " + version
    return log.split(heading, 1)[1].split("\n## ", 1)[0].strip() or "Riff " + version


def prepare(root, new, lines):
    manifest = root / "Cargo.toml"
    lock = root / "Cargo.lock"
    history = root / "CHANGELOG.md"
    extension = root / "browser/manifest.json"
    toml = manifest.read_text("utf-8")
    previous = tomllib.loads(toml)["workspace"]["package"]["version"]
    if parse(new) <= parse(previous):
        raise ValueError(f"Укажите версию выше {previous}")
    if not lines or any(not line.strip() or "\n" in line or "\r" in line for line in lines):
        raise ValueError("Укажите хотя бы одно изменение, каждое отдельным аргументом")
    replacement = toml.replace(f'version = "{previous}"', f'version = "{new}"', 1)
    if tomllib.loads(replacement)["workspace"]["package"]["version"] != new:
        raise ValueError("Проверьте раздел workspace.package")
    locked = lock.read_text("utf-8")
    for package in ("riff", "riff-player", "riff-protocol"):
        old = f'[[package]]\nname = "{package}"\nversion = "{previous}"'
        if locked.count(old) != 1:
            raise ValueError(f"Проверьте версию {package} в Cargo.lock")
        locked = locked.replace(old, old.replace(previous, new))
    tomllib.loads(locked)
    link = json.loads(extension.read_text("utf-8"))
    if link.get("version") != previous:
        raise ValueError("Проверьте версию в browser/manifest.json")
    link["version"] = new
    linked = json.dumps(link, ensure_ascii=False, indent=2) + "\n"
    changelog = history.read_text("utf-8")
    head, body = changelog.split("\n\n", 1)
    entry = "\n".join("- " + line.strip() for line in lines)
    manifest.write_text(replacement, encoding="utf-8", newline="\n")
    lock.write_text(locked, encoding="utf-8", newline="\n")
    extension.write_text(linked, encoding="utf-8", newline="\n")
    history.write_text(f"{head}\n\n## {new}\n\n{entry}\n\n{body}", encoding="utf-8", newline="\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="X.Y.Z или notes для вывода описания")
    parser.add_argument("changes", nargs="*")
    args = parser.parse_args()
    if args.version == "notes":
        version = tomllib.loads((ROOT / "Cargo.toml").read_text("utf-8"))["workspace"]["package"]["version"]
        print(notes((ROOT / "CHANGELOG.md").read_text("utf-8"), version))
        return
    try:
        prepare(ROOT, args.version, args.changes)
    except ValueError as exc:
        parser.error(str(exc))
    print(f"Готова версия {args.version}. Публикация запускается тегом v{args.version}.")


if __name__ == "__main__":
    main()
