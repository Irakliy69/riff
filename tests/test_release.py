import json
from pathlib import Path
import tempfile
import tomllib
import unittest

from scripts import package, release

METADATA = ("Cargo.toml", "Cargo.lock", "CHANGELOG.md", "browser/manifest.json")


class Publishing(unittest.TestCase):
    def test_prepare_does_not_change_real_project_or_dependencies(self):
        before = package.RELEASE
        new = ".".join([before.split(".")[0], str(int(before.split(".")[1]) + 1), "0"])
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            real = {name: (package.ROOT / name).read_bytes() for name in METADATA}
            (root / "browser").mkdir()
            for name, data in real.items():
                (root / name).write_bytes(data)
            with self.assertRaises(ValueError):
                release.prepare(root, before, ["Проверка"])
            with self.assertRaises(ValueError):
                release.prepare(root, new, [])
            # A mismatched extension version stops the release before anything is written.
            extension = root / "browser/manifest.json"
            linked = json.loads(real["browser/manifest.json"])
            extension.write_text(json.dumps(linked | {"version": "0.0.0"}), "utf-8")
            with self.assertRaises(ValueError):
                release.prepare(root, new, ["Проверка"])
            extension.write_bytes(real["browser/manifest.json"])
            for name, data in real.items():
                self.assertEqual((root / name).read_bytes(), data, name)

            release.prepare(root, new, ["Новый звук", "Новый вид"])
            toml = tomllib.loads((root / "Cargo.toml").read_text("utf-8"))
            self.assertEqual(toml["workspace"]["package"]["version"], new)
            old_lock = tomllib.loads((package.ROOT / "Cargo.lock").read_text("utf-8"))
            new_lock = tomllib.loads((root / "Cargo.lock").read_text("utf-8"))
            for a, b in zip(old_lock["package"], new_lock["package"], strict=True):
                if a["name"] in ("riff", "riff-player", "riff-protocol"):
                    self.assertEqual(a | {"version": new}, b)
                else:
                    self.assertEqual(a, b)
            self.assertEqual(json.loads(extension.read_text("utf-8")), linked | {"version": new})
            notes = release.notes((root / "CHANGELOG.md").read_text("utf-8"), new)
            self.assertEqual(notes, "- Новый звук\n- Новый вид")
            for name, data in real.items():
                self.assertEqual((package.ROOT / name).read_bytes(), data, name)

        # upgrade.rs feeds this same response to the update check of the old and new versions.
        template = (package.ROOT / "tests/data/upgrade.json").read_text("utf-8")
        response = json.loads(template.replace("{version}", new))
        self.assertEqual(response["tag_name"], "v" + new)
        self.assertEqual(response["name"], "Riff v" + new)
        self.assertEqual(response["body"], notes)
        self.assertEqual(sorted(asset["name"] for asset in response["assets"]),
                         sorted([f"Riff_{new}_{suffix}" for suffix in package.FILES] + ["SHA256SUMS"]))

    def test_stable_tags_only(self):
        self.assertEqual(release.parse("1.2.3"), (1, 2, 3))
        for value in ("01.2.3", "v1.0.0", "1.0.0-rc.1", "1.0.0+2", "1.2.3\n", "a", "1.0.70000"):
            with self.assertRaises(ValueError):
                release.parse(value)

    def test_incomplete_or_extra_assets_cannot_be_published(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for suffix in package.FILES:
                with self.assertRaises(SystemExit):
                    package.checksums(root)
                (root / f"Riff_{package.RELEASE}_{suffix}").write_bytes(b"0" * 100_000)
            package.checksums(root)
            lines = (root / "SHA256SUMS").read_text("utf-8").splitlines()
            self.assertEqual(len(lines), 5)
            self.assertTrue(all(len(line.split()[0]) == 64 for line in lines))
            (root / "stale.zip").write_bytes(b"bogus")
            with self.assertRaises(SystemExit):
                package.checksums(root)

    def test_download_pattern_matches_packaging(self):
        source = (package.ROOT / "src/updates.rs").read_text("utf-8").split("#[cfg(test)]", 1)[0]
        for suffix in package.FILES:
            self.assertIn('Riff_{version}_' + suffix, source)

    def test_release_workflow_guards(self):
        workflow = (package.ROOT / ".github/workflows/desktop.yml").read_text("utf-8")
        self.assertIn("RIFF_UPDATE_REPO: " + "$" + "{{ github.repository }}", workflow)
        self.assertIn('test "$GITHUB_REF_NAME" = "v$version"', workflow)
        self.assertIn("needs: build", workflow)
        self.assertIn("github.event_name == 'push'", workflow)
        self.assertIn("--verify-tag --latest", workflow)
        self.assertNotIn("pull_request_target", workflow)
        self.assertEqual(workflow.count("contents: write"), 1)


if __name__ == "__main__":
    unittest.main()
