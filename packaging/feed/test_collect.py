import copy
import unittest

from collect import GITHUB, ID, landing, normalize


def release():
    tag = "26.68"
    assets = []
    for arch in ("x86_64", "aarch64"):
        filename = f"synology-drive-sync-{tag}-windows-{arch}.zip"
        assets.append({"name": filename, "digest": "sha256:" + "a" * 64, "state": "uploaded", "size": 1,
                       "browser_download_url": f"{GITHUB}/releases/download/{tag}/{filename}"})
    return {"tag_name": tag, "prerelease": False, "draft": False, "published_at": "2026-12-11T00:00:00Z", "assets": assets}


class SynologyTests(unittest.TestCase):
    def test_exact_published_asset_and_nested_paths(self):
        package = normalize(release())
        self.assertEqual(ID, "Supermarsx.SynologyDriveSync")
        self.assertEqual(package["id"], ID)
        self.assertEqual(package["publisher"], "supermarsx")
        self.assertEqual(package["version"], "26.68")
        installers = package["installers"]
        self.assertEqual([x["architecture"] for x in installers], ["x64", "arm64"])
        self.assertEqual([x["nestedFile"] for x in installers], [
            "synology-drive-sync-26.68-windows-x86_64/synology-drive-sync.exe",
            "synology-drive-sync-26.68-windows-aarch64/synology-drive-sync.exe",
        ])
        page = landing(package)
        self.assertIn("https://supermarsx.github.io/synology-drive-sync/package-feed/chocolatey/index.json", page)
        self.assertIn("choco install supermarsx.synologydrivesync", page)
        self.assertNotIn("choco install mariana.synologydrivesync", page)
        self.assertIn("The old ID still receives upgrades", page)

    def test_rejects_nonstable_or_incomplete_release(self):
        stable = release()
        cases = []
        for field in ("prerelease", "draft"):
            cases.append(dict(stable, **{field: True}))
        cases.append(dict(stable, assets=stable["assets"][:1]))
        cases.append(dict(stable, assets=stable["assets"] + stable["assets"][:1]))
        for field, value in (("digest", ""), ("browser_download_url", "https://elsewhere.invalid/file.zip"),
                             ("state", "open"), ("size", 0)):
            mutated = copy.deepcopy(stable)
            mutated["assets"][0][field] = value
            cases.append(mutated)
        for case in cases:
            with self.subTest(case=case), self.assertRaises(ValueError):
                normalize(case)


if __name__ == "__main__":
    unittest.main()
