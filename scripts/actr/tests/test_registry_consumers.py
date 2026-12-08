#!/usr/bin/env python3
"""Check that clean consumers can resolve the registry dependencies."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest


REPO = Path(__file__).resolve().parents[3]


class RegistryConsumersTest(unittest.TestCase):
    def test_source_consumer_resolves_without_workspace_overrides(self):
        with tempfile.TemporaryDirectory(prefix="actr-source-consumer-") as directory:
            root = Path(directory)
            (root / "src").mkdir()
            (root / "src/main.rs").write_text("fn main() {}\n")
            manifest = root / "Cargo.toml"
            manifest.write_text(f'''[package]
name = "actr-source-consumer-check"
version = "0.1.0"
edition = "2024"

[workspace]

[dependencies]
actr-hyper = {{ path = {json.dumps((REPO / 'crates/actr-hyper').as_posix())}, features = ["test-utils"] }}
loran-stun = {{ path = {json.dumps((REPO / 'crates/loran-stun').as_posix())} }}
loran-turn = {{ path = {json.dumps((REPO / 'crates/loran-turn').as_posix())} }}
''')
            shutil.copyfile(REPO / "Cargo.lock", root / "Cargo.lock")
            subprocess.run(
                ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(manifest)],
                stdout=subprocess.DEVNULL,
                check=True,
            )
            subprocess.run(
                [sys.executable, str(REPO / "scripts/actr/check-rtc-dependencies.py"), "--manifest", str(manifest)],
                check=True,
            )

    def test_generated_app_has_no_workspace_overrides(self):
        template = REPO / "crates/actr-cli/fixtures/rust/Cargo.toml.hbs"
        self.assertNotIn("patch", tomllib.loads(template.read_text()))

    def test_loran_consumer_published_sqlx_resolves_with_patched_sqlite(self):
        dependencies = tomllib.loads((REPO / "Cargo.toml").read_text())["workspace"]["dependencies"]
        sqlx = dependencies["sqlx"]
        rusqlite = dependencies["rusqlite"]
        with tempfile.TemporaryDirectory(prefix="actr-registry-sqlx-") as directory:
            root = Path(directory)
            (root / "src").mkdir()
            (root / "src/main.rs").write_text("fn main() {}\n")
            manifest = root / "Cargo.toml"
            manifest.write_text(f'''[package]
name = "actr-registry-sqlx-check"
version = "0.1.0"
edition = "2024"

[workspace]

[dependencies]
sqlx = {{ version = {json.dumps(sqlx["version"])}, default-features = false, features = ["runtime-tokio", "sqlite"] }}
rusqlite = {{ version = {json.dumps(rusqlite["version"])}, features = ["bundled"] }}
''')
            subprocess.run(["cargo", "generate-lockfile", "--manifest-path", str(manifest)], check=True)
            packages = tomllib.loads((root / "Cargo.lock").read_text())["package"]
            sqlite = [package for package in packages if package["name"] == "libsqlite3-sys"]
            self.assertEqual(len(sqlite), 1)
            self.assertGreaterEqual(tuple(map(int, sqlite[0]["version"].split("."))), (0, 39, 0))
            for name in ("sqlx", "sqlx-sqlite"):
                matches = [package for package in packages if package["name"] == name]
                self.assertEqual(len(matches), 1)
                self.assertEqual(matches[0]["version"], sqlx["version"].removeprefix("="))
                self.assertEqual(matches[0]["source"], "registry+https://github.com/rust-lang/crates.io-index")


if __name__ == "__main__":
    unittest.main()
