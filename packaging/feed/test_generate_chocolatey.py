import copy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from xml.etree import ElementTree as ET

from collect import ID, LEGACY_ID, normalize
from generate_chocolatey import NUSPEC, generate, render
from test_collect import release


def installer(arch, kind="msi", **fields):
    asset = {
        "architecture": arch, "sha256": "a" * 64 if arch == "x64" else "b" * 64,
        "type": kind, "url": f"https://github.com/supermarsx/my-project/releases/download/v1.2/asset-{arch}.{kind}",
    }
    asset.update(fields)
    return asset


def package(*installers, **fields):
    p = {
        "id": "Supermarsx.DeskSwitcheroo", "name": "Supermarsx & tests", "publisher": "supermarsx",
        "description": "Windows manager", "version": "1.2",
        "homepage": "https://github.com/supermarsx/my-project",
        "license": "MIT", "licenseUrl": "https://github.com/supermarsx/my-project/blob/main/LICENSE",
        "installers": list(installers),
    }
    p.update(fields)
    return p


class ChocolateyTests(unittest.TestCase):
    def test_exact_pinned_native_and_product_code(self):
        pid, nuspec, install, uninstall = render(package(installer("x64"), installer("arm64")))
        self.assertEqual(pid, "supermarsx.deskswitcheroo")
        xml = ET.fromstring(nuspec)
        self.assertEqual(xml.findtext(f".//{{{NUSPEC}}}id"), pid)
        self.assertEqual(xml.findtext(f".//{{{NUSPEC}}}version"), "1.2.0")
        self.assertEqual(xml.findtext(f".//{{{NUSPEC}}}title"), "Supermarsx & tests")
        self.assertIn("v1.2/asset-arm64.msi", install)
        self.assertIn("v1.2/asset-x64.msi", install)
        self.assertIn("-Checksum $asset.Sha -ChecksumType 'sha256'", install)
        self.assertLess(install.index("Get-ChocolateyWebFile"), install.index("OpenDatabase"))
        self.assertIn("Property = 'ProductCode'", install)
        self.assertIn("/x $productCode /qn /norestart", uninstall)
        self.assertNotIn("Get-UninstallRegistryKey", uninstall)
        self.assertNotIn("installed-user-sid", uninstall)

    def test_per_user_enforces_service_and_identity(self):
        _, _, install, uninstall = render(package(installer("x64", scope="user")))
        for script in (install, uninstall):
            self.assertIn("S-1-5-18", script)
            self.assertIn("installed-user-sid.txt", script)
        self.assertIn(".Trim() -ne $sid", uninstall)
        self.assertNotIn("'ARM64' {", install)
        self.assertIn("default { throw", install)

    def test_portable_only_one_shim(self):
        _, _, install, uninstall = render(package(installer("x64", "zip", nestedFile="bin/entry point.exe", nestedAlias="my-tool")))
        self.assertIn(r"bin\entry point.exe", install)
        self.assertIn("Install-ChocolateyZipPackage", install)
        self.assertIn("-Checksum $asset.Sha -ChecksumType 'sha256'", install)
        self.assertIn("Install-BinFile -Name $asset.Alias -Path $entry", install)
        self.assertIn("'.ignore'", install)
        self.assertIn("Uninstall-BinFile -Name 'my-tool'", uninstall)
        self.assertNotIn("Remove-Item", uninstall)

    def test_rejects_artifact_path_or_checksum_errors(self):
        valid = installer("x64")
        for bad in (
            dict(valid, sha256="placeholder"),
            dict(valid, url="http://github.com/supermarsx/project/releases/download/1.2/app.msi"),
            dict(valid, url="https://github.com/elsewhere/project/releases/download/1.2/app.msi"),
            dict(valid, url="https://github.com/supermarsx/project/releases/latest/download/app.msi"),
            dict(valid, url="https://github.com/supermarsx/project/releases/download/1.2/app.msi?nonce=x"),
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                render(package(bad))
        for bad in ("../app.exe", r"C:\app.exe", r"\\server\app.exe", "CON.exe", "bin/../app.exe", "bin//app.exe"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                render(package(installer("x64", "zip", nestedFile=bad, nestedAlias="foo")))

    def test_duplicate_or_mixed_installers_fail(self):
        with self.assertRaises(ValueError):
            render(package(installer("x64"), installer("x64")))
        with self.assertRaises(ValueError):
            render(package(installer("x64", scope="user"), installer("arm64", scope="machine")))
        with tempfile.TemporaryDirectory() as d:
            output = Path(d) / "output"
            p = package(installer("x64"))
            with self.assertRaises(ValueError):
                generate({"packages": [p, copy.deepcopy(p)]}, output)
            self.assertFalse(output.exists())

    def test_synology_legacy_and_canonical_packages_guard_shared_shim(self):
        catalog = {"packages": [normalize(release())]}
        with tempfile.TemporaryDirectory() as d:
            output = Path(d)
            generate(catalog, output)
            self.assertEqual([p["id"] for p in catalog["packages"]], [ID])
            ids = {ID.lower(), LEGACY_ID.lower()}
            self.assertEqual({p.name for p in output.iterdir()}, ids)
            for pid in ids:
                (other,) = ids - {pid}
                nuspec = ET.parse(output / pid / f"{pid}.nuspec")
                self.assertEqual(nuspec.findtext(f".//{{{NUSPEC}}}id"), pid)
                self.assertEqual(nuspec.findtext(f".//{{{NUSPEC}}}version"), "26.68.0")
                tools = output / pid / "tools"
                install = (tools / "chocolateyInstall.ps1").read_text()
                self.assertIn(f"'lib/{other}'", install)
                self.assertLess(install.index("throw 'The packages share"), install.index("Install-ChocolateyZipPackage"))
                self.assertIn("synology-drive-sync-26.68-windows-aarch64.zip", install)
                self.assertIn("synology-drive-sync-26.68-windows-x86_64.zip", install)
                self.assertIn("Uninstall-BinFile -Name 'synology-drive-sync'",
                              (tools / "chocolateyUninstall.ps1").read_text())

    def test_output_file_names_and_cli(self):
        with tempfile.TemporaryDirectory() as d:
            import json
            temp = Path(d)
            catalog = temp / "catalog.json"
            catalog.write_text(json.dumps({"packages": [package(installer("x64"))]}))
            result = subprocess.run([sys.executable, str(Path(__file__).with_name("generate_chocolatey.py")), str(catalog), str(temp / "out")], check=True)
            self.assertEqual(result.returncode, 0)
            out = temp / "out" / "supermarsx.deskswitcheroo"
            self.assertTrue((out / "supermarsx.deskswitcheroo.nuspec").is_file())
            self.assertTrue((out / "tools" / "chocolateyInstall.ps1").is_file())
            self.assertTrue((out / "tools" / "chocolateyUninstall.ps1").is_file())


if __name__ == "__main__":
    unittest.main()
