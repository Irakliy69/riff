from pathlib import Path
import tempfile
import tomllib
import unittest

from scripts import package, release


class Publishing(unittest.TestCase):
    def test_prepare_does_not_change_real_project_or_dependencies(self):
        before = package.RELEASE
        new = ".".join([before.split(".")[0], str(int(before.split(".")[1]) + 1), "0"])
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            for name in ("Cargo.toml", "Cargo.lock", "CHANGELOG.md"):
                (root / name).write_bytes((package.ROOT / name).read_bytes())
            with self.assertRaises(ValueError):
                release.prepare(root, before, ["Проверка"])
            with self.assertRaises(ValueError):
                release.prepare(root, new, [])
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
            self.assertEqual(release.notes((root / "CHANGELOG.md").read_text("utf-8"), new),
                             "- Новый звук\n- Новый вид")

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
