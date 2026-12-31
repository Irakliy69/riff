import os
from pathlib import Path
import plistlib
import shutil
from subprocess import CompletedProcess
import sys
import tempfile
import unittest
from unittest.mock import patch

from scripts import package, smoke_install


class InstallerTests(unittest.TestCase):
    @patch("scripts.package.time.sleep")
    @patch("scripts.package.subprocess.run")
    def test_only_busy_disk_images_are_retried(self, run, sleep):
        run.side_effect = [CompletedProcess([], 1, stderr="Resource busy"), CompletedProcess([], 0)]
        package.disk_image("detach", "/temporary/mount")
        sleep.assert_called_once_with(1)
        run.side_effect = [CompletedProcess([], 1, stderr="Bad image")]
        with self.assertRaisesRegex(RuntimeError, "Bad image"):
            package.disk_image("create", "test.dmg")

    def test_nsis_paths_with_spaces_do_not_quote_the_last_argument(self):
        for flag in ("/D", "_?"):
            command = smoke_install.nsis(r"C:\Build output\Riff.exe", flag, r"C:\Test user\Riff")
            self.assertEqual(command, rf'"C:\Build output\Riff.exe" /S {flag}=C:\Test user\Riff')

    def test_mac_bundle_declares_the_binary_architecture_and_version(self):
        for arch, native in (("x64", "x86_64"), ("arm64", "arm64")):
            with self.subTest(arch=arch), tempfile.TemporaryDirectory() as td:
                folder = Path(td)
                for binary in package.binaries(folder):
                    binary.write_bytes(binary.name.encode())
                with patch.object(package, "run") as run:
                    contents = package.mac_bundle(folder, folder, arch) / "Contents"
                self.assertEqual(run.call_count, 2)
                for binary in package.binaries(folder):
                    run.assert_any_call("lipo", binary, "-verify_arch", native)
                    self.assertEqual((contents / "MacOS" / binary.name).read_bytes(), binary.read_bytes())
                metadata = plistlib.loads((contents / "Info.plist").read_bytes())
                self.assertEqual(metadata["CFBundleShortVersionString"], package.RELEASE)
                self.assertEqual(metadata["CFBundleExecutable"], "riff")
                self.assertEqual(metadata["LSMinimumSystemVersion"], package.MACOS_MINIMUM)

    @unittest.skipUnless(sys.platform == "linux", "Cross-packaging on Linux")
    def test_extracted_app_must_keep_contents_and_execution_permissions(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            app, extracted = root / "Riff.app", root / "mount"
            binary = app / "Contents/MacOS/riff"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"test")
            binary.chmod(0o755)
            shutil.copytree(app, extracted / app.name)
            (extracted / "Applications").symlink_to("/Applications")
            package.check_extracted_bundle(app, extracted)
            installed = extracted / binary.relative_to(root)
            installed.chmod(0o644)
            with self.assertRaisesRegex(SystemExit, "executable permissions"):
                package.check_extracted_bundle(app, extracted)
            installed.write_bytes(b"fail")
            with self.assertRaisesRegex(SystemExit, "DMG verification"):
                package.check_extracted_bundle(app, extracted)

    @patch("scripts.package.subprocess.check_output")
    def test_macos_linkage_requires_output_frameworks_and_no_capture_taps(self, check):
        libraries = "\n".join(f"/{x}.framework/Versions/A/{x}" for x in
                              ("CoreAudio", "AudioToolbox", "MediaPlayer"))
        helper = "/WebKit.framework/Versions/A/WebKit"
        check.side_effect = [libraries, "_AudioUnitInitialize", helper, ""]
        package.check_mac_linkage(Path("/example"))
        check.side_effect = [libraries, "_AudioHardwareDestroyProcessTap"]
        with self.assertRaisesRegex(SystemExit, "capture dependencies"):
            package.check_mac_linkage(Path("/example"))
        check.side_effect = [libraries, "_AudioUnitInitialize", "other"]
        with self.assertRaisesRegex(SystemExit, "Missing WebKit"):
            package.check_mac_linkage(Path("/example"))

    @unittest.skipUnless(sys.platform == "linux", "Linux package test")
    def test_linux_program_check_rejects_mismatched_or_missing_components(self):
        with tempfile.TemporaryDirectory() as td:
            folder = Path(td)
            main, helper = package.binaries(folder)
            main.write_text('#!/bin/sh\necho "Riff 0.1.0 (test/riff)"\n', "utf-8")
            helper.write_text("#!/bin/sh\nexit 0\n", "utf-8")
            for binary in (main, helper):
                binary.chmod(0o755)
            for version, repo, reason in [
                ("0.1.0", "incorrect/repo", "repository"),
                ("0.2.0", "test/riff", "version"),
                ("0.1.0", "test/riff", "unexpected response"),
            ]:
                with self.assertRaisesRegex(RuntimeError, reason):
                    smoke_install.check_programs(folder, version, repo, os.environ)
            helper.unlink()
            with self.assertRaisesRegex(RuntimeError, "Missing installed"):
                smoke_install.check_programs(folder, "0.1.0", "test/riff", os.environ)

    def test_release_checks_installed_programs_before_saving_artifacts(self):
        workflow = (package.ROOT / ".github/workflows/desktop.yml").read_text("utf-8")
        check = workflow.index("python scripts/smoke_install.py")
        self.assertLess(workflow.index("Package native binaries"), check)
        self.assertLess(check, workflow.index("actions/upload-artifact@"))

    @unittest.skipUnless(sys.platform == "linux", "Linux package test")
    def test_old_installer_without_link_never_launches_the_gui(self):
        with tempfile.TemporaryDirectory() as td:
            main, helper = package.binaries(Path(td))
            main.write_text(
                '#!/bin/sh\ncase "$1" in\n'
                '  --version) echo "Riff 0.1.2 (test/riff)";;\n'
                '  --help) echo "Riff 0.1.2 --version";;\n'
                '  *) exit 2;;\nesac\n', "utf-8")
            helper.write_text('#!/bin/sh\necho "missing player configuration" >&2\nexit 1\n', "utf-8")
            for binary in (main, helper):
                binary.chmod(0o755)
            smoke_install.check_programs(Path(td), "0.1.2", None, os.environ)


if __name__ == "__main__":
    unittest.main()
