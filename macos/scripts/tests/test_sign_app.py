#!/usr/bin/env python3
"""Exercise real nested bundle signing without reading the user's Keychain."""
from __future__ import annotations

import os
import platform
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timedelta


MACOS = Path(__file__).resolve().parents[2]
SIGN_APP = MACOS / "scripts/sign-app.sh"
BUILD_APP = MACOS / "scripts/build-app.sh"
PACKAGE_DMG = MACOS / "scripts/package-dmg.sh"
VERIFY_DMG = MACOS.parent / ".github/scripts/verify_macos_dmg.sh"
sys.path.insert(0, str(MACOS / "scripts"))
from macos_distribution_profile import APP_GROUP, APP_GROUPS, APP_ID, TEAM_ID, provisioned_entitlements


class DistributionProfileTests(unittest.TestCase):
    team = "0123456789"
    bundle = "io.actrium.signing-fixture"

    def setUp(self) -> None:
        self.claims = {APP_GROUPS: [APP_GROUP], "com.apple.security.app-sandbox": True}
        self.profile = {
            "Platform": ["OSX"],
            "TeamIdentifier": [self.team],
            "ApplicationIdentifierPrefix": [self.team],
            "ProvisionsAllDevices": True,
            "ExpirationDate": datetime.utcnow() + timedelta(days=1),
            "Entitlements": {APP_ID: f"{self.team}.{self.bundle}", APP_GROUPS: [APP_GROUP]},
        }

    def prepare(self) -> dict:
        return provisioned_entitlements(self.profile, self.bundle, self.claims, self.team)

    def test_prepares_the_existing_entitlements_and_profile_identity(self) -> None:
        self.assertEqual(self.prepare(), {
            **self.claims,
            APP_ID: f"{self.team}.{self.bundle}",
            TEAM_ID: self.team,
        })

    def test_rejects_a_profile_for_the_other_bundle(self) -> None:
        self.profile["Entitlements"][APP_ID] += ".renderer"
        with self.assertRaisesRegex(ValueError, "bundle identifier"):
            self.prepare()

    def test_rejects_a_profile_missing_the_shared_group(self) -> None:
        self.profile["Entitlements"][APP_GROUPS] = ["group.io.actrium.other"]
        with self.assertRaisesRegex(ValueError, "App Groups"):
            self.prepare()

    def test_rejects_a_bundle_missing_the_shared_group(self) -> None:
        self.claims.pop(APP_GROUPS)
        with self.assertRaisesRegex(ValueError, "shared App Group"):
            self.prepare()

    def test_rejects_an_expired_profile(self) -> None:
        self.profile["ExpirationDate"] = datetime.utcnow() - timedelta(days=1)
        with self.assertRaisesRegex(ValueError, "expired"):
            self.prepare()

    def test_rejects_a_profile_for_another_team(self) -> None:
        self.profile["TeamIdentifier"] = ["9876543210"]
        with self.assertRaisesRegex(ValueError, "signing team"):
            self.prepare()

    def test_rejects_a_profile_limited_to_registered_devices(self) -> None:
        self.profile.pop("ProvisionsAllDevices")
        with self.assertRaisesRegex(ValueError, "Developer ID distribution profile"):
            self.prepare()


@unittest.skipUnless(sys.platform == "darwin", "requires macOS codesign")
class SigningTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.fixture_directory = tempfile.TemporaryDirectory(prefix="actrium-signing-fixture-")
        cls.root = Path(cls.fixture_directory.name)
        cls.template = cls.root / "Actrium.app"
        source = cls.root / "fixture.c"
        source.write_text("int main(void) { return 0; }\n", encoding="utf-8")

        def bundle(path: Path, executable: str, identifier: str) -> None:
            (path / "Contents/MacOS").mkdir(parents=True)
            resources = path / "Contents/Resources"
            resources.mkdir()
            (resources / "fixture.txt").write_text("original\n", encoding="utf-8")
            (path / "Contents/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleIdentifier": identifier,
                "CFBundleExecutable": executable,
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": "1.0.0",
                "CFBundleVersion": "1",
            }))
            subprocess.run(["xcrun", "clang", str(source), "-o", str(path / "Contents/MacOS" / executable)], check=True)

        bundle(cls.template, "Actrium", "io.actrium.signing-fixture")
        helper = cls.template / "Contents/Helpers/ActriumRenderer.app"
        bundle(helper, "ActriumRenderer", "io.actrium.signing-fixture.renderer")
        for parent in (cls.template, helper):
            frameworks = parent / "Contents/Frameworks"
            frameworks.mkdir()
            subprocess.run([
                "xcrun", "clang", "-dynamiclib", str(source), "-o", str(frameworks / "libFixture.dylib")
            ], check=True)
            framework = frameworks / "Fixture.framework"
            version = framework / "Versions/A"
            (version / "Resources").mkdir(parents=True)
            (version / "Resources/Info.plist").write_bytes(plistlib.dumps({
                "CFBundleIdentifier": "io.actrium.fixture",
                "CFBundleExecutable": "Fixture",
                "CFBundlePackageType": "FMWK",
                "CFBundleVersion": "1",
            }))
            subprocess.run(["xcrun", "clang", "-dynamiclib", str(source), "-o", str(version / "Fixture")], check=True)
            (framework / "Versions/Current").symlink_to("A")
            (framework / "Fixture").symlink_to("Versions/Current/Fixture")
            (framework / "Resources").symlink_to("Versions/Current/Resources")

    @classmethod
    def tearDownClass(cls) -> None:
        cls.fixture_directory.cleanup()

    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory(prefix="actrium signing test ")
        self.addCleanup(self.directory.cleanup)
        self.app = Path(self.directory.name) / "Actrium.app"
        shutil.copytree(self.template, self.app, symlinks=True)
        self.environment = dict(os.environ)
        for name in ("IDENTITY_NAME", "KEYCHAIN_PATH", "CODESIGN_TIMESTAMP", "APP_ENTITLEMENTS", "RENDERER_ENTITLEMENTS",
                     "APP_PROVISIONING_PROFILE", "RENDERER_PROVISIONING_PROFILE", "TEAM_ID"):
            self.environment.pop(name, None)

    def run_signer(self, **environment: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", str(SIGN_APP), str(self.app)],
            env={**self.environment, **environment}, capture_output=True, text=True,
        )

    def sign_fixture(self) -> None:
        # Ad hoc identities are confined to these disposable test bundles.
        result = self.run_signer(IDENTITY_NAME="-", CODESIGN_TIMESTAMP="none")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def verify(self) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["codesign", "--verify", "--deep", "--strict", str(self.app)], capture_output=True, text=True,
        )

    def test_identity_is_required_before_signing(self) -> None:
        binary = self.app / "Contents/MacOS/Actrium"
        original = binary.read_bytes()
        result = self.run_signer()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("signing requires IDENTITY_NAME", result.stderr)
        self.assertEqual(binary.read_bytes(), original)

    def test_interactive_build_rejects_missing_and_ad_hoc_identities(self) -> None:
        for identity in ("", "-"):
            with self.subTest(identity=identity):
                result = subprocess.run(
                    ["bash", str(BUILD_APP)], env={**self.environment, "IDENTITY_NAME": identity},
                    capture_output=True, text=True,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("interactive builds require a fixed IDENTITY_NAME", result.stderr)

    def test_signs_nested_code_and_preserves_each_process_entitlements(self) -> None:
        self.sign_fixture()
        self.assertEqual(self.verify().returncode, 0)
        for relative, sandbox in (("", False), ("Contents/Helpers/ActriumRenderer.app", True)):
            with self.subTest(bundle=relative):
                result = subprocess.run(
                    ["codesign", "-d", "--entitlements", ":-", str(self.app / relative)],
                    capture_output=True, check=True,
                )
                entitlements = plistlib.loads(result.stdout)
                self.assertEqual(entitlements["com.apple.security.app-sandbox"], sandbox)
                self.assertTrue(entitlements["com.apple.security.cs.allow-jit"])

    def test_seals_nested_resources_and_can_resign_an_updated_build(self) -> None:
        self.sign_fixture()
        resource = self.app / "Contents/Helpers/ActriumRenderer.app/Contents/Resources/fixture.txt"
        resource.write_text("updated build\n", encoding="utf-8")
        self.assertNotEqual(self.verify().returncode, 0, "Modified helper resources must invalidate the outer seal")
        self.sign_fixture()
        self.assertEqual(self.verify().returncode, 0)

    def test_nested_signing_failure_is_not_ignored(self) -> None:
        helper = self.app / "Contents/Helpers/ActriumRenderer.app/Contents/MacOS/ActriumRenderer"
        helper.unlink()
        result = self.run_signer(IDENTITY_NAME="-", CODESIGN_TIMESTAMP="none")
        self.assertNotEqual(result.returncode, 0)

    def test_profile_pair_is_required_before_signing(self) -> None:
        binary = self.app / "Contents/MacOS/Actrium"
        original = binary.read_bytes()
        result = self.run_signer(IDENTITY_NAME="-", APP_PROVISIONING_PROFILE="host.provisionprofile")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("provide both", result.stderr)
        self.assertEqual(binary.read_bytes(), original)

    def test_signed_dmg_requires_both_profiles_before_building(self) -> None:
        result = subprocess.run(
            ["bash", str(PACKAGE_DMG)], env=self.environment, capture_output=True, text=True,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("a signed DMG requires both", result.stderr)

    def test_missing_renderer_directory_is_rejected_before_signing(self) -> None:
        binary = self.app / "Contents/MacOS/Actrium"
        original = binary.read_bytes()
        shutil.rmtree(self.app / "Contents/Helpers/ActriumRenderer.app")
        result = self.run_signer(IDENTITY_NAME="-", CODESIGN_TIMESTAMP="none")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing renderer helper", result.stderr)
        self.assertEqual(binary.read_bytes(), original)

    @unittest.skipUnless(platform.machine() == "arm64", "requires an Apple Silicon fixture")
    def test_validation_image_cannot_pass_release_signature_checks(self) -> None:
        root = self.app.parent
        image_content = root / "image-content"
        image_content.mkdir()
        shutil.move(self.app, image_content / self.app.name)
        self.app = image_content / self.app.name
        (image_content / "Applications").symlink_to("/Applications")
        (self.app / "Contents/Resources/system.jsbundle").write_text("fixture\n", encoding="utf-8")
        self.sign_fixture()
        image = root / "Actrium.dmg"
        subprocess.run(
            ["hdiutil", "create", "-volname", "Actrium Signing Fixture", "-srcfolder", str(image_content),
             "-format", "UDZO", str(image)],
            capture_output=True, check=True,
        )
        verify = ["bash", str(VERIFY_DMG), str(image), "1.0.0", "1"]
        validation = subprocess.run([*verify, "false"], capture_output=True, text=True)
        self.assertEqual(validation.returncode, 0, validation.stdout + validation.stderr)
        checksum = image.with_suffix(".dmg.sha256")
        checksum.unlink()
        subprocess.run(
            ["codesign", "--sign", "-", "--timestamp=none", str(image)],
            capture_output=True, check=True,
        )
        subprocess.run(["codesign", "--verify", "--strict", str(image)], capture_output=True, check=True)
        release = subprocess.run([*verify, "true", "0123456789"], capture_output=True, text=True)
        self.assertNotEqual(release.returncode, 0, release.stdout + release.stderr)
        self.assertIn("code failed to satisfy specified code requirement", release.stderr)
        self.assertFalse(checksum.exists())


if __name__ == "__main__":
    unittest.main()
