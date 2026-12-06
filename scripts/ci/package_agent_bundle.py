"""Assemble and deterministically pack `locald-agent.app` for signed macOS releases."""

from __future__ import annotations

import argparse
import io
import os
from pathlib import Path
import shutil
import stat
import tarfile
from xml.sax.saxutils import escape


INFO_PLIST_TEMPLATE = """<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>com.locald.agent</string>
    <key>CFBundleExecutable</key>
    <string>locald-agent</string>
    <key>CFBundleName</key>
    <string>locald</string>
    <key>CFBundleDisplayName</key>
    <string>locald</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>{short_version}</string>
    <key>CFBundleVersion</key>
    <string>{bundle_version}</string>
    <key>LSUIElement</key>
    <true/>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSDocumentsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored in your Documents folder.</string>
    <key>NSDesktopFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored on your Desktop.</string>
    <key>NSDownloadsFolderUsageDescription</key>
    <string>locald reads project configuration and runs local development services for projects stored on your Downloads folder.</string>
</dict>
</plist>
"""


def _escape_xml(value: str) -> str:
    return escape(value, {'"': "&quot;", "'": "&apos;"})


def render_agent_info_plist(short_version: str, bundle_version: str) -> str:
    """Render `Contents/Info.plist` matching `crates/locald-cli/build.rs`."""
    return INFO_PLIST_TEMPLATE.format(
        short_version=_escape_xml(short_version),
        bundle_version=_escape_xml(bundle_version),
    )


def assemble_bundle(
    binary: Path,
    output: Path,
    short_version: str,
    build_version: str | None = None,
) -> None:
    """Assemble an unsigned `locald-agent.app` directory layout."""
    if binary.is_symlink():
        raise RuntimeError(f"Agent binary must not be a symlink: {binary}")
    resolved = binary.resolve(strict=True)
    mode = resolved.stat().st_mode
    if not stat.S_ISREG(mode) or not (mode & stat.S_IXUSR):
        raise RuntimeError(
            f"Agent binary must be a regular owner-executable file: {binary}"
        )

    bundle_version = build_version if build_version is not None else short_version

    output.mkdir(parents=True, exist_ok=False)
    contents_dir = output / "Contents"
    macos_dir = contents_dir / "MacOS"
    resources_dir = contents_dir / "Resources"
    contents_dir.mkdir(mode=0o755)
    macos_dir.mkdir(mode=0o755)
    resources_dir.mkdir(mode=0o755)

    info_plist_path = contents_dir / "Info.plist"
    info_plist_path.write_text(
        render_agent_info_plist(short_version, bundle_version),
        encoding="utf-8",
    )
    os.chmod(info_plist_path, 0o644)

    target_binary = macos_dir / "locald-agent"
    shutil.copyfile(resolved, target_binary)
    os.chmod(target_binary, 0o755)
    os.chmod(output, 0o755)


def _collect_entries(bundle_dir: Path) -> list[tuple[str, Path, bool, int]]:
    """Collect sorted relative POSIX entries from `bundle_dir` while rejecting symlinks."""
    entries: list[tuple[str, Path, bool, int]] = []

    def walk(current: Path, rel_prefix: str) -> None:
        children = sorted(current.iterdir(), key=lambda item: item.name)
        for child in children:
            rel_path = f"{rel_prefix}/{child.name}" if rel_prefix else child.name
            meta = child.lstat()
            if stat.S_ISLNK(meta.st_mode):
                raise RuntimeError(
                    f"Symlinks are not permitted inside locald-agent.app: {child}"
                )
            if stat.S_ISDIR(meta.st_mode):
                entries.append((rel_path, child, True, 0o755))
                walk(child, rel_path)
            elif stat.S_ISREG(meta.st_mode):
                mode = 0o755 if (meta.st_mode & 0o111) != 0 else 0o644
                entries.append((rel_path, child, False, mode))
            else:
                raise RuntimeError(
                    f"Unsupported file type inside locald-agent.app: {child}"
                )

    walk(bundle_dir, "")
    entries.sort(key=lambda item: item[0])
    return entries


def pack_bundle(bundle_dir: Path, output: Path) -> None:
    """Pack a signed/stapled `locald-agent.app` directory into a deterministic GNU tar."""
    if not bundle_dir.is_dir() or bundle_dir.is_symlink():
        raise RuntimeError(
            f"Bundle path must be a real directory: {bundle_dir}"
        )

    entries = _collect_entries(bundle_dir)
    entry_map = {rel_path: (is_dir, mode) for rel_path, _, is_dir, mode in entries}

    if "Contents/Info.plist" not in entry_map or entry_map["Contents/Info.plist"][0]:
        raise RuntimeError("locald-agent.app is missing regular file Contents/Info.plist")
    exe_entry = entry_map.get("Contents/MacOS/locald-agent")
    if exe_entry is None or exe_entry[0] or (exe_entry[1] & 0o111) == 0:
        raise RuntimeError(
            "locald-agent.app is missing executable Contents/MacOS/locald-agent"
        )

    output.parent.mkdir(parents=True, exist_ok=True)
    tmp_output = output.with_name(f".{output.name}.tmp.{os.getpid()}")
    try:
        with tarfile.open(tmp_output, "w", format=tarfile.GNU_FORMAT) as archive:
            for rel_path, abs_path, is_dir, mode in entries:
                info = tarfile.TarInfo(name=rel_path)
                info.mtime = 0
                info.uid = 0
                info.gid = 0
                info.uname = ""
                info.gname = ""
                info.mode = mode
                if is_dir:
                    info.type = tarfile.DIRTYPE
                    info.size = 0
                    archive.addfile(info)
                else:
                    payload = abs_path.read_bytes()
                    info.type = tarfile.REGTYPE
                    info.size = len(payload)
                    archive.addfile(info, io.BytesIO(payload))
        os.replace(tmp_output, output)
    except Exception:
        tmp_output.unlink(missing_ok=True)
        raise


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="mode", required=True)

    assemble = subparsers.add_parser("assemble")
    assemble.add_argument("--binary", required=True, type=Path)
    assemble.add_argument("--output", required=True, type=Path)
    assemble.add_argument("--version", required=True)
    assemble.add_argument("--build-version", default=None)

    pack = subparsers.add_parser("pack")
    pack.add_argument("--bundle", required=True, type=Path)
    pack.add_argument("--output", required=True, type=Path)

    args = parser.parse_args()
    if args.mode == "assemble":
        assemble_bundle(args.binary, args.output, args.version, args.build_version)
    else:
        pack_bundle(args.bundle, args.output)


if __name__ == "__main__":
    main()
