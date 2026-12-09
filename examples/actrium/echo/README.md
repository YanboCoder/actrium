# Echo at Actrium

Actrium can open an Echo App and call its running Service over
WebRTC. This directory also contains a loopback demo that starts a local stack.

## Run an Echo App in Actrium on macOS

Use an App whose signed [App Profile](../../../actr/protocols/app-profile.md)
selects the Echo Front and Service. The full App ID is `<app_id>@<domain>`,
and its Actrium address is `actr://<domain>/<app_id>`. The ID stays fixed when
the Profile changes package versions.

### Start the Service

If the Realm owner already has the Service running, skip to opening Actrium
and use a browser invite. To run your own Service, create an Echo App you own
and select the published Echo Front and Service packages.

Build `actr` from this checkout if needed. Install the repository's Rust
and Protobuf build dependencies, `wasm-pack`, and `jq` before running these commands
from the repository root.

```bash
bash packages/actr-web/scripts/sync-cli-assets.sh --build
cargo build --locked -p actr-cli --bin actr
export PATH="$PWD/target/debug:$PATH"
```

The Service requires a Realm owner client key. To enroll a new Service host,
the owner can issue an invite for their own member ID with
`actr app invite --key <owner-key-file> --member <owner-member-id>`.
On the Service host, run `actr app join - --output service-owner-client.json`
and pass the invite on stdin.

With the owner client key ready, prepare the Service directory from the
repository root. Use the full ID of your Echo App in the command below.

```bash
run_dir="$(mktemp -d)"
full_app_id='echo@realm.example'
cp examples/actrium/echo/realm-service.toml "$run_dir/actr.toml"
install -m 600 /path/to/service-owner-client.json "$run_dir/service-owner-client.json"
actr app fetch-packages --app "$full_app_id" --output "$run_dir/packages" > "$run_dir/packages.json"
cp "$(jq -er '.service' "$run_dir/packages.json")" "$run_dir/echo-service.actr"
```

Set `deployment.realm` in the copied `actr.toml` to the full App ID. Set the
Issuer, signaling, and ICE endpoints using the App Profile. Set the trusted
Publisher key and the allowed Front type to match the selected packages.
Start the Service once the config matches the App.

```bash
actr run --config "$run_dir/actr.toml" --hyper-dir "$run_dir/hyper"
```

Wait for `ActrNode started` and leave this terminal running. The runtime verifies
that the package was signed by the configured Publisher. The example ACL allows
only the selected Echo Front type in the same Realm.

### Open Actrium

On an Apple silicon Mac with the Xcode SDK required by the project, install
Node.js, pnpm, CocoaPods, CMake, Protobuf, and `uniffi-bindgen` 0.31.1. Build
both sets of Swift bindings from the same checkout as the browser.

```bash
pnpm install --frozen-lockfile --ignore-scripts
node packages/actrium/scripts/patch-react-native-macos.js
(cd macos && pod install)
scripts/actrium/build-actrium-rust-bindings.sh apple-macos
ACTR_BUILD_PROFILE=debug ACTR_XCFRAMEWORK_TARGETS=macos \
  CMAKE_POLICY_VERSION_MINIMUM=3.5 packages/actr-swift/build-xcframework.sh
open macos/Actrium.xcworkspace
```

In Xcode, select **Actrium** and **My Mac**, configure your Apple Development
signing identity, and run the app. Keep the bundle ID and signing identity
stable between builds so the browser can reuse its Keychain-backed Realm
identity. If macOS requests Keychain access for your signed build, authorize
it before sending a message.

Enter your Echo App's `actr://<domain>/<app_id>` address and press Return.
On first use, ask the Realm owner for a separate browser invite, then enter
it and select **Redeem**.

Enter `hello` in Echo Chat and select **Send**. The conversation should show
`echo: hello`. The browser fetches the Front from the signed App Profile and
resolves the running Service Actr of the selected type over the Realm network.

## Run the loopback demo on macOS

```text
Echo Keel Guest
  -> Actrium `actr.call` Host capability
  -> loopback-only client Actr Host
  -> Loran discovery and signaling
  -> WebRTC
  -> Wasmtime Echo Actr
```

The loopback gateway is a Host boundary, not an application-facing network
API. It accepts generic Actr route keys and protobuf payload bytes, listens
only on `127.0.0.1`, and dispatches into the signed client workload. The Keel
Guest cannot access signaling credentials, Actr IDs, or WebRTC directly.

From this directory:

```bash
./run-macos.sh
```

The runner builds all three signed `.actr` packages, starts Loran and the two Actr
Hosts, verifies one real echo call, builds Actrium, and opens the Echo UI package.
Use `--no-open` for a non-interactive build and end-to-end verification.

The Guest package declares the `actr.call` Host capability in `app/manifest.toml`.
Its only Actr-specific knowledge is the Echo protobuf wire format and the
route key `echo.EchoService.Echo`.

## Components

- `app/`: the Echo Keel Guest loaded by Actrium.
- `../../actr/rust/package-echo/client-guest/`: the client workload that discovers
  and calls the remote Echo service.
- `../../actr/rust/package-echo/client/`: the client Actr Host and Actrium's
  loopback capability gateway.
- `../../actr/rust/echo-actr/`: the Wasmtime Echo Actr workload.
- `../../../crates/loran-server/`: Loran infrastructure used for discovery, signaling,
  identity, STUN, and TURN in this example.

The HTTP gateway address defaults to `127.0.0.1:8391`. A Host embedding can
override the endpoint with `globalThis.__ACTRIUM_ACTR_GATEWAY_URL__` before the
Actrium runtime starts.
