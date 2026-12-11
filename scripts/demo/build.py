#!/usr/bin/env python3
"""Stage the public CLI and DSM AppWindow demos inside the mdBook Pages output."""
import json
import re
import shutil
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

root = Path(__file__).resolve().parents[2]
output = Path(sys.argv[1]).resolve() if len(sys.argv) > 1 else root / "target/site"
demo = output / "demo"
ui = root / "packaging/synology/ui-src"
harness = root / "scripts/readme-assets/ui"


def recordings():
    """Recover the three display transcripts from the repo's real CLI capture."""
    source = ET.parse(root / "docs/assets/cli-sync.svg")
    rows = ["".join(el.itertext()) for el in source.iter("{http://www.w3.org/2000/svg}text")]
    parts = []
    for row in rows:
        if row.startswith("$ synology-drive-sync "):
            parts.append([])
        elif parts and row:
            # The SVG emulator wraps at 120 columns, even mid-word.
            if parts[-1] and row[0].islower():
                parts[-1][-1] += row
            else:
                parts[-1].append(row)
    if len(parts) != 3 or not all(parts):
        raise SystemExit("Expected the real README capture to contain plan, sync, and repeated sync.")
    result = dict(zip(("plan", "sync", "again"), map("\n".join, parts), strict=True))
    for key, marker in (("plan", "no remote changes were made"), ("sync", "Sync complete:"),
                        ("again", "Already in sync")):
        if marker not in result[key]:
            raise SystemExit(f"Unexpected real CLI capture: {key}")
    return result


shutil.copytree(root / "docs/demo", demo, dirs_exist_ok=True)
(demo / "recordings.mjs").write_text("export default " + json.dumps(recordings()) + ";\n")
dsm = demo / "dsm"
(dsm / "dist").mkdir(exist_ok=True)
shutil.copy(ui / "dist/style.css", dsm / "dist")
# Only rebase the packaged icon URL; the production AppWindow is otherwise unchanged.
bundle = (ui / "dist/SynologyDriveSync.js").read_text()
(dsm / "dist/SynologyDriveSync.js").write_text(bundle.replace(
    "/webman/3rdparty/synology-drive-sync/images/icon_64.png", "./icon.svg"
))
shutil.copy(ui / "node_modules/vue/dist/vue.min.js", dsm / "vue.js")
shutil.copy(root / "packaging/synology/package/ui/images/icon.svg", dsm / "icon.svg")
shutil.copy(harness / "dsm-stubs.js", dsm)
snapshot = subprocess.check_output(
    ["node", "-e", "process.stdout.write(JSON.stringify(require(process.argv[1]).snapshot()))",
     str(harness / "demo-data.js")],
    text=True,
)
(dsm / "snapshot.js").write_text("window.__SDSYNC_DEMO_SNAPSHOT__ = " + snapshot + ";\n")
style = re.search(r"<style>(.+?)</style>", (harness / "page.html").read_text(), re.S)
if not style:
    raise SystemExit("README AppWindow harness styles not found")
(dsm / "window.css").write_text(style.group(1) + """
.notice {
  display:flex; flex-wrap:wrap; align-items:center; gap:.3rem .8rem;
  padding:.55rem .85rem; background:#141b23; color:#e7edf3; font:14px/1.35 system-ui,sans-serif;
}
.notice a { color:#b6dcff; } .notice a:focus-visible { outline:2px solid #84e4b7; }
#app { inset:56px 1rem 1rem; overflow:auto; }
#app > .demo-app-instance { min-height:380px; }
@media (max-width:640px) { #app { inset:84px .4rem .4rem; } }
""")
