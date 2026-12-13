#!/usr/bin/env python3
"""Read the exact published Synology Drive Sync Windows release identities."""
import argparse
import html
import json
import os
import re
import sys
import urllib.request
from pathlib import Path

REPO = "supermarsx/synology-drive-sync"
GITHUB = f"https://github.com/{REPO}"
PAGES = "https://supermarsx.github.io/synology-drive-sync/package-feed"
ID = "Supermarsx.SynologyDriveSync"
LEGACY_ID = "Mariana.SynologyDriveSync"
SHA256 = re.compile(r"sha256:([a-f0-9]{64})")


def get_release():
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "synology-drive-sync-package-feed"}
    if token := os.getenv("GH_TOKEN"):
        headers["Authorization"] = f"Bearer {token}"
    request = urllib.request.Request(f"https://api.github.com/repos/{REPO}/releases/latest", headers=headers)
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.load(response)


def normalize(release):
    if not isinstance(release, dict):
        raise ValueError("release unavailable")
    tag = release.get("tag_name", "")
    match = re.fullmatch(r"(?:v)?([0-9]+\.[0-9]+(?:\.[0-9]+)?)", tag)
    if release.get("draft") is not False or release.get("prerelease") is not False or not release.get("published_at") or not match:
        raise ValueError(f"not a published stable release: {tag!r}")
    assets = {}
    for asset in release.get("assets", []):
        filename = asset.get("name")
        if filename in assets:
            raise ValueError(f"duplicate asset: {filename!r}")
        assets[filename] = asset
    installers = []
    for arch, suffix in (("x64", "x86_64"), ("arm64", "aarch64")):
        stem = f"synology-drive-sync-{tag}-windows-{suffix}"
        filename = f"{stem}.zip"
        asset = assets.get(filename, {})
        digest = SHA256.fullmatch(asset.get("digest") or "")
        url = f"{GITHUB}/releases/download/{tag}/{filename}"
        if (not digest or asset.get("browser_download_url") != url or asset.get("state") != "uploaded"
                or not isinstance(asset.get("size"), int) or asset["size"] <= 0):
            raise ValueError(f"required verified {arch} asset missing: {filename}")
        installers.append({"architecture": arch, "url": url, "sha256": digest[1], "type": "zip",
                           "scope": "user", "nestedFile": f"{stem}/synology-drive-sync.exe",
                           "nestedAlias": "synology-drive-sync"})
    version = match[1]
    return {"id": ID, "name": "Synology Drive Sync", "publisher": "supermarsx",
            "description": "One-way Synology File Station sync CLI.", "version": version,
            "homepage": GITHUB, "license": "MIT", "licenseUrl": f"{GITHUB}/blob/main/license.md",
            "releaseUrl": f"{GITHUB}/releases/tag/{tag}", "installers": installers}


def landing(package):
    source = f"{PAGES}/chocolatey/index.json"
    return f"""<!doctype html><html lang="en"><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Synology Drive Sync Windows packages</title>
<style>body{{font:1rem/1.6 system-ui,sans-serif;max-width:50rem;margin:auto;padding:2rem;color:#172135;background:#f8fafc}}
a{{color:#1149a5}}pre{{overflow:auto;padding:1rem;background:#edf2f7;border-radius:.4rem}}</style>
<h1>Synology Drive Sync Windows packages</h1>
<p>Release <a href="{html.escape(package['releaseUrl'], quote=True)}">{html.escape(package['version'])}</a>
for Windows x64 and ARM64. The CLI ZIPs are pinned to their release SHA-256 digests.</p>
<h2>Chocolatey 2.0+</h2>
<pre>choco source add --name=supermarsx-synology --source={source}
choco install {ID.lower()} --source={source}
choco upgrade {ID.lower()} --source={source}</pre>
<p>Already using <code>{LEGACY_ID.lower()}</code>? The old ID still receives upgrades.
To switch IDs, uninstall the old Chocolatey package first, then install the new one.
Do not install both: they use the same command. Your sync configuration is separate from the package.</p>
<p>This is the project’s own feed, not Chocolatey Community. See the <a href="../installation.html">installation guide</a>
or the <a href="catalog.json">machine-readable catalog</a>.</p></html>"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--fixture", type=Path, help="Local GitHub release JSON")
    args = parser.parse_args()
    try:
        release = json.loads(args.fixture.read_text(encoding="utf-8")) if args.fixture else get_release()
        package = normalize(release)
        args.out.mkdir(parents=True, exist_ok=True)
        args.out.joinpath("catalog.json").write_text(json.dumps({"packages": [package]}, indent=2) + "\n", encoding="utf-8")
        args.out.joinpath("index.html").write_text(landing(package), encoding="utf-8")
    except (ValueError, KeyError, TypeError, OSError) as exc:
        sys.exit(f"Feed not refreshed: {exc}")


if __name__ == "__main__":
    main()
