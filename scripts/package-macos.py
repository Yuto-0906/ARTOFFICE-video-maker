#!/usr/bin/env python3
"""Build, relocate, verify and optionally notarize a macOS DMG."""
from __future__ import annotations

import argparse
import importlib.util
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
APP_NAME = "ARTOFFICE広報動画作成ソフト"
EXECUTABLE_NAME = "artoffice-video-maker"
BUNDLE_IDENTIFIER = "com.yuto0906.artoffice-video-maker"
MIN_MACOS_VERSION = "15.0"


def load_module(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


tools = load_module("macos_build_tools", "build-macos-tools.py")
signing = load_module("macos_signing", "macos-signing.py")


def workspace_version() -> str:
    cargo_toml = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', cargo_toml)
    if not match:
        raise RuntimeError("Cargo.toml からワークスペースバージョンを取得できませんでした。")
    return match.group(1)


def checked(args: list[str], env: dict | None = None) -> str:
    result = subprocess.run(args, cwd=ROOT, env=env, text=True, capture_output=True)
    if result.returncode:
        # Command arguments may contain notarization credentials; never print them.
        raise RuntimeError(signing.redact(f"{Path(args[0]).name} failed:\n{result.stdout}\n{result.stderr}"))
    return result.stdout


def apple_ticket_check(args: list[str]) -> str:
    for attempt in range(4):
        try:
            return checked(args)
        except RuntimeError as error:
            transient = any(message in str(error).lower() for message in (
                "network connection", "cloudkit", "timed out", "temporarily", "error 68",
                "could not validate ticket", "the network connection was lost",
            ))
            if not transient or attempt == 3:
                raise
            print(f"Apple ticket service connection failed; retry {attempt + 1}/3", flush=True)
            time.sleep(2 ** attempt)
    raise AssertionError("unreachable")


def make_info_plist(version: str) -> bytes:
    payload = {
        "CFBundleName": APP_NAME,
        "CFBundleDisplayName": APP_NAME,
        "CFBundleIdentifier": BUNDLE_IDENTIFIER,
        "CFBundleVersion": version,
        "CFBundleShortVersionString": version,
        "CFBundleExecutable": EXECUTABLE_NAME,
        "CFBundleIconFile": "icon.icns",
        "CFBundlePackageType": "APPL",
        "LSMinimumSystemVersion": MIN_MACOS_VERSION,
        "NSHighResolutionCapable": True,
        "NSSupportsAutomaticGraphicsSwitching": True,
        "NSHumanReadableCopyright": "Copyright © 2026 ARTOFFICE",
        "CFBundleDocumentTypes": [
            {
                "CFBundleTypeName": "ARTOFFICE Project",
                "CFBundleTypeRole": "Editor",
                "LSHandlerRank": "Owner",
                "CFBundleTypeExtensions": ["aovproj"],
                "CFBundleTypeIconFile": "icon.icns",
            }
        ],
    }
    return plistlib.dumps(payload)


def assemble_app_bundle(target: str, version: str, stage_root: Path) -> Path:
    built_bin = ROOT / "target" / target / "release" / EXECUTABLE_NAME
    if not built_bin.is_file():
        raise RuntimeError(f"Built binary not found: {built_bin}")

    app_bundle = stage_root / f"{APP_NAME}.app"
    if app_bundle.exists():
        shutil.rmtree(app_bundle)

    contents = app_bundle / "Contents"
    macos_dir = contents / "MacOS"
    resources_dir = contents / "Resources"
    macos_dir.mkdir(parents=True, exist_ok=True)
    resources_dir.mkdir(parents=True, exist_ok=True)

    (contents / "Info.plist").write_bytes(make_info_plist(version))
    (contents / "PkgInfo").write_bytes(b"APPL????")

    target_bin = macos_dir / EXECUTABLE_NAME
    shutil.copy2(built_bin, target_bin)
    target_bin.chmod(0o755)

    vendor = ROOT / "vendor-tools"
    for tool_name in ("ffmpeg", "ffprobe"):
        src = vendor / "ffmpeg" / "bin" / tool_name
        if not src.is_file():
            raise RuntimeError(f"Bundled tool not found: {src}")
        dst = macos_dir / tool_name
        shutil.copy2(src, dst)
        dst.chmod(0o755)

    icon_src = ROOT / "assets" / "icons" / "icon.icns"
    if not icon_src.is_file():
        raise RuntimeError(f"App icon not found: {icon_src}")
    shutil.copy2(icon_src, resources_dir / "icon.icns")

    fonts_src = vendor / "resources" / "fonts"
    if fonts_src.is_dir():
        shutil.copytree(fonts_src, resources_dir / "fonts", dirs_exist_ok=True)
    licenses_src = vendor / "licenses"
    if licenses_src.is_dir():
        shutil.copytree(licenses_src, resources_dir / "licenses", dirs_exist_ok=True)

    for rel_src, rel_dst in (
        ("tools.macos.lock.json", "tools.macos.lock.json"),
        ("THIRD_PARTY_NOTICES.md", "THIRD_PARTY_NOTICES.md"),
        ("docs/USER_GUIDE_JA.md", "USER_GUIDE_JA.md"),
        ("docs/MAC_TEST_CHECKLIST.md", "MAC_TEST_CHECKLIST.md"),
    ):
        candidate = ROOT / rel_src
        if candidate.is_file():
            shutil.copy2(candidate, resources_dir / rel_dst)

    return app_bundle


def sign_bundle(application: Path, identity: str, hardened_runtime: bool) -> None:
    macos_dir = application / "Contents" / "MacOS"
    extra = ["--options", "runtime", "--timestamp"] if hardened_runtime else []
    for name in ("ffmpeg", "ffprobe", EXECUTABLE_NAME):
        checked(["codesign", "--force", "--sign", identity, *extra, str(macos_dir / name)])
    checked(["codesign", "--force", "--deep", "--sign", identity, *extra, str(application)])
    checked(["codesign", "--verify", "--deep", "--strict", "--verbose=2", str(application)])


def notarize_app(application: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="ARTOFFICE app submit ") as temporary:
        archive = Path(temporary) / "app.zip"
        checked(["ditto", "-c", "-k", "--keepParent", str(application), str(archive)])
        result = checked([
            "xcrun", "notarytool", "submit", str(archive), "--apple-id", os.environ["APPLE_ID"],
            "--password", os.environ["APPLE_PASSWORD"], "--team-id", os.environ["APPLE_TEAM_ID"],
            "--wait", "--timeout", "60m", "--output-format", "json",
        ])
    response = json.loads(result)
    if response.get("status") != "Accepted":
        raise RuntimeError(f"App notarization failed: {response.get('status')} ({response.get('id')})")
    apple_ticket_check(["xcrun", "stapler", "staple", str(application)])
    apple_ticket_check(["xcrun", "stapler", "validate", str(application)])
    checked(["spctl", "--assess", "--type", "execute", str(application)])


def notarize_dmg(dmg: Path) -> None:
    checked(["codesign", "--force", "--sign", os.environ["APPLE_SIGNING_IDENTITY"],
             "--timestamp", str(dmg)])
    result = checked([
        "xcrun", "notarytool", "submit", str(dmg), "--apple-id", os.environ["APPLE_ID"],
        "--password", os.environ["APPLE_PASSWORD"], "--team-id", os.environ["APPLE_TEAM_ID"],
        "--wait", "--timeout", "60m", "--output-format", "json",
    ])
    response = json.loads(result)
    if response.get("status") != "Accepted":
        raise RuntimeError(f"DMG notarization failed: {response.get('status')} ({response.get('id')})")
    apple_ticket_check(["xcrun", "stapler", "staple", str(dmg)])
    apple_ticket_check(["xcrun", "stapler", "validate", str(dmg)])
    checked(["spctl", "--assess", "--type", "open", "--context", "context:primary-signature", str(dmg)])


def create_disk_image(application: Path, dmg: Path) -> None:
    dmg.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="ARTOFFICE DMG payload ") as temporary:
        payload = Path(temporary)
        checked(["ditto", str(application), str(payload / application.name)])
        (payload / "Applications").symlink_to("/Applications")
        checked(["hdiutil", "create", "-ov", "-format", "UDZO", "-volname", "ARTOFFICE",
                 "-srcfolder", str(payload), str(dmg)])
    checked(["hdiutil", "verify", str(dmg)])


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=("aarch64-apple-darwin", "x86_64-apple-darwin"), required=True)
    parser.add_argument("--signed", action="store_true")
    options = parser.parse_args()
    if sys.platform != "darwin":
        raise RuntimeError("macOS packaging requires a macOS runner")
    architecture = "arm64" if options.target.startswith("aarch64") else "x86_64"
    label = "arm64" if architecture == "arm64" else "x64"
    version = workspace_version()

    env = os.environ.copy()
    if not options.signed:
        env = {key: value for key, value in env.items() if not key.startswith("APPLE_")}
        identity = "-"
    else:
        identity = env["APPLE_SIGNING_IDENTITY"]

    checked(["cargo", "build", "--release", "-p", "aov-app", "--target", options.target], env=env)

    bundle_stage = ROOT / "target" / options.target / "release" / "bundle"
    application = assemble_app_bundle(options.target, version, bundle_stage / "macos")
    dmg = bundle_stage / "dmg" / f"ARTOFFICE-macos-{label}.dmg"

    for executable in (application / "Contents" / "MacOS").iterdir():
        if executable.is_file():
            tools.verify_binary(executable, architecture)

    sign_bundle(application, identity, hardened_runtime=options.signed)
    if options.signed:
        notarize_app(application)

    create_disk_image(application, dmg)
    if options.signed:
        notarize_dmg(dmg)

    with tempfile.TemporaryDirectory(prefix="ARTOFFICE 移動後 ") as temporary:
        root = Path(temporary)
        moved = root / application.name
        mount = root / "DMG"
        mount.mkdir()
        checked(["hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", str(mount), str(dmg)])
        try:
            contained = mount / application.name
            checked(["codesign", "--verify", "--deep", "--strict", str(contained)])
            if options.signed:
                apple_ticket_check(["xcrun", "stapler", "validate", str(contained)])
            checked(["ditto", str(contained), str(moved)])
            clean_env = {key: value for key, value in os.environ.items()
                         if not key.startswith(("AOV_", "DYLD_", "APPLE_"))}
            clean_env.update({"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "AOV_BUNDLED_ONLY": "1"})
            output = checked([str(moved / "Contents" / "MacOS" / EXECUTABLE_NAME),
                              "--verify-runtime", str(root / "検証結果")], env=clean_env)
            report = json.loads(output.strip().splitlines()[-1])
            if report["status"] != "passed":
                raise RuntimeError("Relocated runtime check failed")
            for name in ("ffmpeg", "ffprobe", "font"):
                if not Path(report[name]).is_relative_to(moved):
                    raise RuntimeError(f"Runtime check used a dependency outside the app: {name}")
            checked(["codesign", "--verify", "--deep", "--strict", str(moved)])
            if options.signed:
                apple_ticket_check(["xcrun", "stapler", "validate", str(moved)])
                checked(["spctl", "--assess", "--type", "execute", str(moved)])
        finally:
            checked(["hdiutil", "detach", str(mount)])

    artifacts = ROOT / "artifacts"
    artifacts.mkdir(exist_ok=True)
    destination = artifacts / f"ARTOFFICE-video-maker-v{version}-macos-{label}.dmg"
    shutil.copy2(dmg, destination)
    destination.with_name(destination.name + ".sha256").write_text(
        f"{tools.sha256(destination)}  {destination.name}\n", encoding="ascii"
    )
    (artifacts / f"macos-{label}-verification.json").write_text(json.dumps({
        **report, "architecture": architecture, "signedAndNotarized": options.signed,
        "dmgContentsVerified": True,
        "guiVerified": False, "physicalHardwareAccelerationVerified": False,
    }, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Verified DMG: {destination.name}; signed/notarized={options.signed}")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(signing.redact(str(error)), file=sys.stderr)
        sys.exit(1)
