# Actr Web Requirements

## Document Status

- Version: `v0.2.0-draft`
- Created: `2025-01-10`
- Last updated: `2026-05-21`
- Status: current user-facing requirements draft

## Overview

Actr Web adapts the Actrium runtime to browser environments. The current browser path is Option U / wasm-bindgen: the wasm-bindgen `*_bg.wasm` is stored as the signed `.actr` package binary, its JavaScript glue is stored as the signed `resources/glue.js` resource, and `actr.sw.js` verifies and extracts both before calling `register_guest_workload`.

Component Model and jco remain useful historical context, but they are not the current browser runtime consumption path.

## Goals

- Bring core Actr capabilities to web browsers through WebAssembly.
- Reuse existing Rust runtime logic where practical.
- Provide JavaScript and TypeScript-friendly SDK surfaces.
- Preserve the same actr mental model across native and browser runtimes.
- Support browser-hosted actr workloads where the current examples and runtime path allow it.

## Non-Goals

- Perfect parity with every native capability in the first browser release.
- Reintroducing periodic credential refresh loops or background retry loops that diverge from current repository policy.
- Treating historical Component Model / jco browser bridge documents as current user setup instructions.

## High-Level Architecture

The browser runtime is split into cooperating execution domains:

- DOM-side application and bridge code for browser APIs, UI adjacency, WebRTC coordination, and user-facing events.
- Service Worker-side runtime for shared worker execution, package loading, transport coordination, mailbox-backed processing, and guest dispatch.
- wasm-bindgen guest workload loaded entirely from the verified `.actr`: package binary plus `resources/glue.js`.

## Primary Usage Modes

### Client Mode

The browser discovers and calls remote actrs. This remains the simplest starting point for application developers.

### Browser-Hosted Workload Mode

The browser can host actr workload behavior through the current signed `.actr` wasm-bindgen guest path. The echo example exercises browser-hosted service behavior. The legacy data-stream peer concurrent example is excluded until it migrates away from loose, unverified assets.

### Runtime/Contributor Mode

Framework contributors may work directly with `crates/sw-host`, `packages/web-sdk/src/actr.sw.js`, `packages/actr-dom`, and the CLI asset sync path.

## Functional Requirements

- Remote actr discovery from the browser.
- Request-response RPC calls.
- Stream subscription support.
- Typed code generation for browser clients where generated bindings exist.
- WebRTC-based peer connectivity.
- Signaling and Issuer integration through local or remote loran-compatible services.
- IndexedDB-backed mailbox support where persistence is required.
- Separation between State Path and Fast Path processing.
- Service Worker based guest loading through `actr.sw.js`.
- wasm-bindgen browser guest dispatch through `register_guest_workload`.

## Developer Experience Requirements

- Workspace dependency installation through `pnpm install`.
- Current web runtime asset builds through `bash crates/sw-host/build.sh`.
- CLI asset refresh through `bash scripts/sync-cli-assets.sh --build`.
- Current example smoke path through `bash examples/echo/start-mock.sh`.
- React integration through the currently exported hooks: `useActrClient`, `useServiceCall`, and `useSubscription`.
- Documentation that clearly separates current setup steps from historical architecture notes.

## Runtime and Platform Constraints

- Browser security policies apply, including Service Worker scope, origin, and HTTPS restrictions.
- IndexedDB behavior varies across browsers and browsing modes.
- WebRTC setup depends on signaling, ICE infrastructure, and browser policy.
- WASM size and startup time must remain practical for interactive apps.
- `.actr` packages must contain the wasm-bindgen `*_bg.wasm` as their binary and signed JavaScript glue at `resources/glue.js`.
- Browser package verification is mandatory. Missing usable static trust, registry-only trust, and unresolved `pubkey_file` configurations fail initialization instead of skipping verification.

## Quality Targets

- High code reuse from the native Rust runtime where it fits the browser execution model.
- Predictable type safety across Rust and TypeScript boundaries.
- Practical runtime performance suitable for interactive real-time features.
- A debug path that makes Service Worker, guest loading, transport, and lifecycle failures diagnosable.

## Delivery Priorities

1. Keep the Option U / wasm-bindgen browser path stable and documented.
2. Keep the echo signed-package example runnable, and migrate legacy examples before restoring them to current smoke coverage.
3. Keep CLI-embedded web assets synchronized with canonical web sources.
4. Continue improving generated TypeScript and React integration without documenting unsupported public APIs.

## Related Reading

- [getting-started.md](./getting-started.md)
- [troubleshooting.md](./troubleshooting.md)
- [error-handling.md](./error-handling.md)
- [docs/README.md](./README.md)
- [architecture/README.zh.md](./architecture/README.zh.md)
