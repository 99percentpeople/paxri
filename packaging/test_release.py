"""Exercise stable promotion without creating a tag, uploading files or contacting GHCR."""
from importlib import import_module
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from scripts import release_docs

release = import_module("publish-stable")
dev = import_module("publish-dev")


class ReleaseTest(unittest.TestCase):
    sha = "1" * 40
    image = "sha256:" + "2" * 64

    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.dist = Path(directory.name)
        self.names = (release.ROOT / "packaging/packages.txt").read_text().splitlines()
        for name in self.names:
            (self.dist / name).write_bytes(name.encode())
        (self.dist / "compose.yaml").write_bytes((release.ROOT / "compose.yaml").read_bytes())
        (self.dist / "build.env").write_text(
            f"PAXRI_VERSION=sha-{self.sha}\nPAXRI_IMAGE_DIGEST={self.image}\n")
        self.names += ["compose.yaml", "build.env"]
        (self.dist / "SHA256SUMS").write_text("".join(
            f"{release.digest(self.dist / name)}  {name}\n" for name in self.names))

    def test_exact_build(self):
        image, hashes = release.verify(self.dist, self.sha)
        self.assertEqual(image, self.image)
        self.assertEqual(set(hashes), {*self.names, "SHA256SUMS"})
        with self.assertRaisesRegex(ValueError, "commit"):
            release.verify(self.dist, "3" * 40)
        extra = self.dist / "extra"
        extra.touch()
        with self.assertRaisesRegex(ValueError, "inventory"):
            release.verify(self.dist, self.sha)
        extra.unlink()
        package = self.dist / self.names[0]
        package.write_bytes(b"replaced")
        with self.assertRaisesRegex(ValueError, "checksums"):
            release.verify(self.dist, self.sha)
        package.unlink()
        with self.assertRaisesRegex(ValueError, "inventory"):
            release.verify(self.dist, self.sha)

    def test_release_notes(self):
        version = "0.1.0"
        body = release.notes(version, "owner/project", "123")
        self.assertIn(f"/releases/download/v{version}/paxri-android-arm64.apk", body)
        self.assertNotIn("/tag/dev", body)
        with self.assertRaises(ValueError):
            release.notes("1.0.0-dev", "owner/project", "123")

    @patch.dict(os.environ, GITHUB_SHA=sha, GITHUB_SERVER_URL="https://github.com",
                GITHUB_REPOSITORY="owner/project", GITHUB_RUN_ID="123",
                PAXRI_BUILD_TIMESTAMP="1797661800", PAXRI_UPDATE_SIGNING_KEY="test")
    @patch.object(dev, "sign")
    @patch.object(dev, "api")
    @patch.object(dev, "output")
    def test_dev_publisher_never_promotes_or_edits_stable(self, command, api, sign):
        _, hashes = release.verify(self.dist, self.sha)
        assets = {name: {"digest": digest} for name, digest in hashes.items()}
        stable = {"id": 1, "tag_name": "v0.1.0", "prerelease": False}
        preview = {"id": 2, "tag_name": "dev", "prerelease": True}
        command.side_effect = [json.dumps([[stable, preview]]), f"{self.sha} refs/tags/dev"]
        with patch.object(dev, "Path", return_value=self.dist), \
             patch.object(dev, "release_assets", return_value=assets):
            self.assertTrue(dev.main())
        self.assertEqual(sign.call_args.args[1:3], ("dev", "123"))
        self.assertEqual(sign.call_args.kwargs["timestamp"], 1_797_661_800)
        self.assertEqual(api.call_args.args, ("/2", "PATCH"))
        self.assertIn("dev 2026-12-19 06:30:00 UTC", api.call_args.kwargs["body"])
        self.assertEqual(api.call_count, 1)
        self.assertTrue(api.call_args.kwargs["prerelease"])
        self.assertEqual(api.call_args.kwargs["make_latest"], "false")
        self.assertEqual(command.call_args.args[-1], "refs/tags/dev")

    def test_dev_order_across_migration_and_retries(self):
        current = dict(schema=1, channel="dev", build=50_000_000_000)
        stamp = 1_797_661_800
        self.assertTrue(dev.can_replace(current, stamp, "123"))
        current["timestamp"] = stamp
        self.assertTrue(dev.can_replace(current, stamp + 1, "123"))
        self.assertTrue(dev.can_replace(current, stamp, "50000000000"))
        self.assertFalse(dev.can_replace(current, stamp, "50000000001"))
        self.assertFalse(dev.can_replace(current, stamp - 1, "50000000002"))
        with self.assertRaisesRegex(ValueError, "Unexpected"):
            dev.can_replace(dict(current, channel="stable"), stamp + 1, "123")

    @patch.dict(os.environ, GITHUB_SHA=sha, GITHUB_SERVER_URL="https://github.com",
                GITHUB_REPOSITORY="owner/project", GITHUB_RUN_ID="123",
                PAXRI_BUILD_TIMESTAMP="1797661800", PAXRI_UPDATE_SIGNING_KEY="test")
    @patch.object(dev, "sign")
    @patch.object(dev, "api")
    @patch.object(dev, "output")
    def test_older_dev_run_skips_publication(self, command, api, sign):
        preview = {"id": 2, "tag_name": "dev", "prerelease": True}
        current = dict(schema=1, channel="dev", build=100, timestamp=1_797_661_801)
        command.side_effect = [json.dumps([[preview]]), "signed manifest"]
        with patch.object(dev, "Path", return_value=self.dist), \
             patch.object(dev, "release_assets", return_value={"update.json": {"id": 42}}), \
             patch.object(dev, "verify_manifest", return_value=current) as verify, \
             patch.object(dev.subprocess, "run") as upload:
            self.assertFalse(dev.main())
        verify.assert_called_once_with("signed manifest")
        upload.assert_not_called()
        api.assert_not_called()

    @patch.dict(os.environ, GITHUB_SHA=sha, GITHUB_SERVER_URL="https://github.com",
                GITHUB_REPOSITORY="owner/project")
    def test_archive_links(self):
        files = dict(release_docs.release_files())
        readme = files["README.md"].decode()
        install = files["installation.md"].decode()
        self.assertIn("](installation.md)", readme)
        self.assertIn("](CHANGELOG.md)", install)
        self.assertIn("](https://github.com/owner/project/releases/latest)", install)
        for doc in (readme, install):
            self.assertIn("](https://github.com/owner/project/releases/tag/dev)", doc)
        self.assertIn(f"](https://github.com/owner/project/blob/{self.sha}/docs/usage.md)", readme)
        self.assertIn('src="assets/paxri.svg"', readme)
        self.assertIn("assets/paxri.svg", files)
        self.assertIn("](assets/desktop.png)", readme)
        self.assertIn("assets/desktop.png", files)

    @patch.object(release, "output")
    def test_existing_release_is_never_replaced(self, command):
        command.return_value = '[[{"tag_name":"v0.1.0","draft":false}]]'
        with self.assertRaisesRegex(ValueError, "replace"):
            release.publish("0.1.0", "owner/project", self.sha, "notes", self.image, {})
        self.assertEqual(command.call_count, 1)

    @patch.object(release, "output")
    def test_incomplete_upload_stays_in_draft(self, command):
        command.side_effect = ["[[]]", "", self.sha, self.sha, "", '{"id":1}', "[]", "", "[]"]
        with self.assertRaisesRegex(ValueError, "Uploaded"):
            release.publish("0.1.0", "owner/project", self.sha, "notes", self.image, {"file": "wrong"})
        self.assertFalse(any("draft=false" in c.args or "create" in c.args for c in command.call_args_list))

    @patch.object(release, "output")
    def test_retry_draft_uses_pinned_image_and_skips_completed_uploads(self, command):
        image, hashes = release.verify(self.dist, self.sha)
        draft = {"id": 1, "tag_name": "v0.1.0", "draft": True, "target_commitish": self.sha}
        assets = json.dumps([{"name": k, "digest": v} for k, v in hashes.items()])
        command.side_effect = [json.dumps([[draft]]), "", self.sha, self.sha, "", assets, assets, "", "", ""]
        release.publish("0.1.0", "owner/project", self.sha, "notes", image, hashes)
        calls = [c.args for c in command.call_args_list]
        self.assertFalse(any("upload" in command for command in calls))
        self.assertIn("draft=false", calls[-2])
        self.assertIn("make_latest=true", calls[-2])
        for command in calls[-3::2]:
            self.assertEqual(command[-1], f"ghcr.io/owner/project@{self.image}")


class UpdateManifestTest(unittest.TestCase):
    def test_signatures_and_signed_inventory(self):
        import subprocess
        from update_manifest import sign, verify_manifest
        with TemporaryDirectory() as temp:
            dist = Path(temp)
            key = subprocess.check_output(["openssl", "genpkey", "-algorithm", "Ed25519"])
            pub = subprocess.check_output(["openssl", "pkey", "-pubout", "-outform", "DER"], input=key)
            public = dist / "public.hex"
            public.write_text(pub[-32:].hex())
            hashes = {}
            for name in (release.ROOT / "packaging/packages.txt").read_text().splitlines():
                (dist / name).write_bytes(name.encode())
                hashes[name] = "sha256:" + release.digest(dist / name)
            for channel in ("dev", "stable"):
                sign(dist, channel, "123", hashes, key.decode(), public,
                     timestamp=1_797_661_800 if channel == "dev" else None)
                data = (dist / "update.json").read_bytes()
                payload = verify_manifest(data, public)
                self.assertEqual((payload["channel"], payload["build"]), (channel, 123))
                self.assertEqual(set(payload["packages"]), {
                    name for name in hashes if name.startswith("paxri-") and "docker" not in name
                })
                if channel == "dev":
                    self.assertEqual(payload["timestamp"], 1_797_661_800)
                    envelope = json.loads(data)
                    envelope["payload"] = envelope["payload"].replace("1797661800", "1797661801")
                    with self.assertRaisesRegex(ValueError, "signature"):
                        verify_manifest(json.dumps(envelope), public)
                else:
                    self.assertNotIn("timestamp", payload)
            with self.assertRaisesRegex(ValueError, "Unknown channel"):
                sign(dist, "preview", 123, hashes, key.decode(), public)
            with self.assertRaisesRegex(ValueError, "Signing key"):
                sign(dist, "stable", 123, hashes, key.decode())
            for invalid in (None, 0, -1, 1_797_661_800_000, True):
                with self.assertRaisesRegex(ValueError, "timestamp"):
                    sign(dist, "dev", 123, hashes, key.decode(), public, timestamp=invalid)
            (dist / "paxri-windows-x64.zip").write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "digest"):
                sign(dist, "dev", 123, hashes, key.decode(), public, timestamp=1_797_661_800)
