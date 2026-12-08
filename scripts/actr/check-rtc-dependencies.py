#!/usr/bin/env python3
"""Verify the published RTC and TURN dependency graph."""

import argparse
import json
from pathlib import Path
import subprocess
import tomllib


REPO = Path(__file__).resolve().parents[2]
CLIENT_CRATES = (
    "webrtc", "rtc", "rtc-crypto", "rtc-datachannel", "rtc-dtls", "rtc-ice",
    "rtc-interceptor", "rtc-mdns", "rtc-media", "rtc-rtcp", "rtc-rtp",
    "rtc-sctp", "rtc-sdp", "rtc-shared", "rtc-srtp", "rtc-stun", "rtc-turn",
)
SERVER_CRATES = ("turn", "stun", "webrtc-util")
REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=REPO / "Cargo.toml")
    parser.add_argument("--client-only", action="store_true")
    args = parser.parse_args()
    manifest = args.manifest.resolve()
    config = tomllib.loads((REPO / "Cargo.toml").read_text())
    dependencies = config["workspace"]["dependencies"]
    def dependency_version(dependency):
        if isinstance(dependency, str):
            return dependency, set()
        if isinstance(dependency, dict):
            return dependency.get("version", ""), set(dependency.keys())
        return "", set()

    def pinned_registry_version(names):
        version, keys = dependency_version(dependencies[names[0]])
        if not version.startswith("=") or {"git", "rev", "path", "registry"} & keys:
            raise SystemExit(f"{names[0]} must use an exact crates.io version")
        for name in names:
            dep_version, dep_keys = dependency_version(dependencies[name])
            if dep_version != version or {"git", "rev", "path", "registry"} & dep_keys:
                raise SystemExit(f"{name} must use the same crates.io version as {names[0]}")
        return version.removeprefix("=")

    client_version = pinned_registry_version(("webrtc", "rtc", "rtc-rtp"))
    server_version = pinned_registry_version(("turn_crate", "webrtc-stun", "stun-protocol", "webrtc-util"))
    output = subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--manifest-path", str(manifest)],
        cwd=manifest.parent,
        text=True,
    )
    metadata = json.loads(output)
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    names = CLIENT_CRATES if args.client_only else CLIENT_CRATES + SERVER_CRATES
    resolved = {}
    for name in names:
        matching = [package for package in packages.values() if package["name"] == name and package["id"] in nodes]
        if len(matching) != 1:
            raise SystemExit(f"expected one resolved {name}, found {len(matching)}")
        package = matching[0]
        expected_version = client_version if name in CLIENT_CRATES else server_version
        if package["version"] != expected_version:
            raise SystemExit(f'{name} resolved to version {package["version"]}, expected {expected_version}')
        if package["source"] != REGISTRY:
            raise SystemExit(f'{name} resolved to {package["source"]}, expected {REGISTRY}')
        resolved[name] = package["id"]

    consumers = ("actr-hyper",) if args.client_only else ("actr-hyper", "loran-turn")
    for name in consumers:
        matching = [package for package in packages.values() if package["name"] == name and package["id"] in nodes]
        if len(matching) != 1:
            raise SystemExit(f"expected one resolved {name}, found {len(matching)}")
        resolved[name] = matching[0]["id"]

    edges = [
        ("actr-hyper", "webrtc"),
        ("actr-hyper", "rtc"),
        ("actr-hyper", "rtc-rtp"),
        ("webrtc", "rtc"),
        ("rtc", "rtc-turn"),
        ("rtc", "rtc-rtp"),
    ]
    if not args.client_only:
        edges += [
            ("loran-turn", "turn"),
            ("loran-turn", "webrtc-util"),
            ("turn", "stun"),
            ("turn", "webrtc-util"),
        ]
    for parent, dependency in edges:
        actual = {dep["pkg"] for dep in nodes[resolved[parent]]["deps"]}
        if resolved[dependency] not in actual:
            raise SystemExit(f"{parent} does not use the expected {dependency} source")
    print(f"Verified RTC and TURN sources for {manifest}")


if __name__ == "__main__":
    main()
