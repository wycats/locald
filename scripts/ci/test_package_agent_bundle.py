import os
from pathlib import Path
import stat
import tarfile
import tempfile
import unittest
import xml.etree.ElementTree as ET

import package_agent_bundle as bundle_pkg


class AgentBundlePackagingTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.binary = self.root / "locald-agent"
        self.binary.write_bytes(b"fake-mach-o-agent-bytes")
        self.binary.chmod(0o755)

    def test_assemble_creates_valid_layout_and_info_plist(self):
        bundle = self.root / "locald-agent.app"
        bundle_pkg.assemble_bundle(self.binary, bundle, "0.1.0-rc.1")

        info_plist = bundle / "Contents/Info.plist"
        exe = bundle / "Contents/MacOS/locald-agent"
        resources = bundle / "Contents/Resources"

        self.assertTrue(info_plist.is_file())
        self.assertTrue(exe.is_file())
        self.assertTrue(resources.is_dir())
        self.assertEqual(stat.S_IMODE(info_plist.stat().st_mode), 0o644)
        self.assertEqual(stat.S_IMODE(exe.stat().st_mode), 0o755)
        self.assertEqual(exe.read_bytes(), b"fake-mach-o-agent-bytes")

        root = ET.fromstring(info_plist.read_text(encoding="utf-8"))
        dict_el = root.find("dict")
        self.assertIsNotNone(dict_el)
        children = list(dict_el)
        plist_map = {}
        for idx in range(0, len(children), 2):
            key = children[idx].text
            val = children[idx + 1]
            plist_map[key] = val.tag if val.tag in ("true", "false") else val.text

        self.assertEqual(plist_map["CFBundleIdentifier"], "com.locald.agent")
        self.assertEqual(plist_map["CFBundleExecutable"], "locald-agent")
        self.assertEqual(plist_map["CFBundleName"], "locald")
        self.assertEqual(plist_map["CFBundleShortVersionString"], "0.1.0-rc.1")
        self.assertEqual(plist_map["CFBundleVersion"], "0.1.0-rc.1")
        self.assertEqual(plist_map["LSUIElement"], "true")

    def test_assemble_rejects_non_executable_or_existing_output(self):
        self.binary.chmod(0o644)
        with self.assertRaisesRegex(RuntimeError, "owner-executable"):
            bundle_pkg.assemble_bundle(self.binary, self.root / "app", "0.1.0")

        self.binary.chmod(0o755)
        bundle = self.root / "app"
        bundle_pkg.assemble_bundle(self.binary, bundle, "0.1.0")
        with self.assertRaises(FileExistsError):
            bundle_pkg.assemble_bundle(self.binary, bundle, "0.1.0")

    def test_pack_is_deterministic_strips_metadata_and_keeps_stapled_files(self):
        bundle = self.root / "locald-agent.app"
        bundle_pkg.assemble_bundle(self.binary, bundle, "0.1.0", "0.1.0-rc.1")

        sig_dir = bundle / "Contents/_CodeSignature"
        sig_dir.mkdir(mode=0o755)
        code_resources = sig_dir / "CodeResources"
        code_resources.write_bytes(b"<plist>sig</plist>")
        code_resources.chmod(0o640)

        staple_ticket = bundle / "Contents/CodeResources"
        staple_ticket.write_bytes(b"notary-ticket")
        staple_ticket.chmod(0o644)

        tar_one = self.root / "one.tar"
        tar_two = self.root / "two.tar"
        bundle_pkg.pack_bundle(bundle, tar_one)
        os.utime(code_resources, (1_700_000_000, 1_700_000_000))
        bundle_pkg.pack_bundle(bundle, tar_two)

        self.assertEqual(tar_one.read_bytes(), tar_two.read_bytes())

        with tarfile.open(tar_one, "r") as archive:
            members = archive.getmembers()
            names = [member.name for member in members]
            self.assertEqual(names, sorted(names))
            self.assertIn("Contents/_CodeSignature/CodeResources", names)
            self.assertIn("Contents/CodeResources", names)
            for member in members:
                self.assertEqual(member.mtime, 0)
                self.assertEqual(member.uid, 0)
                self.assertEqual(member.gid, 0)
                self.assertEqual(member.uname, "")
                self.assertEqual(member.gname, "")
                if member.isdir() or member.name == "Contents/MacOS/locald-agent":
                    self.assertEqual(member.mode, 0o755)
                else:
                    self.assertEqual(member.mode, 0o644)

    def test_pack_rejects_symlinks_missing_plist_and_non_executable_agent(self):
        bundle = self.root / "locald-agent.app"
        bundle_pkg.assemble_bundle(self.binary, bundle, "0.1.0")

        symlink_path = bundle / "Contents/Resources/link"
        os.symlink("../Info.plist", symlink_path)
        with self.assertRaisesRegex(RuntimeError, "Symlinks"):
            bundle_pkg.pack_bundle(bundle, self.root / "bad.tar")
        symlink_path.unlink()

        exe = bundle / "Contents/MacOS/locald-agent"
        exe.chmod(0o644)
        with self.assertRaisesRegex(RuntimeError, "executable"):
            bundle_pkg.pack_bundle(bundle, self.root / "bad.tar")
        exe.chmod(0o755)

        (bundle / "Contents/Info.plist").unlink()
        with self.assertRaisesRegex(RuntimeError, "Info.plist"):
            bundle_pkg.pack_bundle(bundle, self.root / "bad.tar")


if __name__ == "__main__":
    unittest.main()
