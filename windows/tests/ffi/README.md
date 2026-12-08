# Windows ACTR baseline

Run from an x64 Visual Studio Developer PowerShell with Rust, .NET 8, Node,
Protobuf, CMake, and Windows SDK on PATH. Build the native libraries from the
same checkout as the bindings.

```powershell
cargo build --locked --release -p actrium-core -p libactr --lib
git clone --depth 1 --branch 'v0.10.0+v0.29.4' https://github.com/NordSecurity/uniffi-bindgen-cs target/windows-bindgen/source-core
$backport = (Resolve-Path windows/tests/ffi/uniffi-0.29-jagged-arrays.patch).Path
git -C target/windows-bindgen/source-core apply --unidiff-zero $backport
cargo install --locked --path target/windows-bindgen/source-core/bindgen --root target/windows-bindgen/core
git clone --depth 1 --branch 'v0.11.0+v0.31.0' https://github.com/NordSecurity/uniffi-bindgen-cs target/windows-bindgen/source-runtime
$backport = (Resolve-Path windows/tests/ffi/uniffi-0.31-async-callbacks.patch).Path
git -C target/windows-bindgen/source-runtime apply $backport
cargo install --locked --path target/windows-bindgen/source-runtime/bindgen --root target/windows-bindgen/runtime
.\windows\tests\ffi\verify.ps1 `
    -CoreBindgen target/windows-bindgen/core/bin/uniffi-bindgen-cs.exe `
    -CoreLibrary target/release/actrium_core.dll `
    -RuntimeBindgen target/windows-bindgen/runtime/bin/uniffi-bindgen-cs.exe `
    -RuntimeLibrary target/release/actr.dll
```

The 0.29 generator needs the jagged-array portion of
[upstream commit 3fcb7ecd](https://github.com/NordSecurity/uniffi-bindgen-cs/commit/3fcb7ecd836588e3bc3c030b47b6ed0a4fa35fe5)
to generate `sequence<bytes>` from the Core UDL. The 0.31 generator needs
[the async callback fix](https://github.com/NordSecurity/uniffi-bindgen-cs/issues/165)
when reading the `actr` component's proc-macro metadata from `actr.dll`. Both DLLs
belong beside the executable. Omit both runtime arguments to exercise
Core alone.

The probe generates short-lived signing keys and loopback test data. It
checks the same Authority, Profile, Publisher, and Front APIs as the macOS
Realm load path, including wrong-key, tampered package, Realm mismatch, and
Publisher rotation cases. The membership check uses a loopback Issuer.
Pass `-GuestBundle` with the Windows-built Echo Guest script to verify an
archive containing the example workload. The generated Realm documents
still select test endpoints and a fixture Service digest.

## Local signed package loading

Set `ACTRIUM_WINDOWS_CORE_BINDGEN` to the absolute path of the patched 0.29
generator, then run `sh scripts/actrium/run-windows.sh` from Git Bash.
Add each trusted Ed25519 public key to `trusted-keys.json` in the [Windows user data root](../../src/WindowsAppPaths.cs)
as an array of objects with a base64 `public_key` property. Use **Open File** and choose an `.actr`
archive. This stage displays the verification result in the browser status.
The probe also verifies the prepared Guest, extracted assets and cache.

Set `ACTRIUM_WINDOWS_RUNTIME_BINDGEN` to the absolute path of the patched
0.31 generator to include `actr.dll` and enable Realm admission. A build
with Core alone can verify signed Realm discovery documents.

## Live Service smoke test

Set `ACTRIUM_WINDOWS_TEST_REALM` to a clean Realm address and run both DLL
probes. For a new invite-only Realm, also set
`ACTRIUM_WINDOWS_TEST_INVITE_STDIN=1` and enter the invite when the probe
prompts on standard input. The console reads the invite without echoing it
and keeps the enrolled DPAPI identity under `target/windows-ffi-probe`.

The live probe admits the device, verifies the published Front, and tests
the direct peer RPC path. It runs the Echo route when the signed Front
declares it. For Responses Service it sends a cancellation for a fresh,
nonexistent stream ID and expects a response indicating no cancellation.
When the signed Front permits reply streams, the probe also registers and
releases an unused stream ID on the real Service session.

## RNW JavaScript bundle

Install the repository workspace dependencies before running the following
commands. The extra dependencies below are installed under `target/`.

```powershell
$root = (Get-Location).Path
$work = New-Item -ItemType Directory -Force target/windows-rnw-baseline
npm install --prefix $work.FullName --ignore-scripts --no-audit --no-fund `
    react@19.0.0 react-native@0.79.6 react-native-windows@0.79.5 `
    @react-native/metro-config@0.79.6 @react-native/babel-preset@0.79.6 `
    @babel/core @react-native-community/cli@15.1.3
Push-Location $work.FullName
try {
    node node_modules/react-native/cli.js bundle `
        --config "$root/windows/tests/rnw/metro.config.cjs" `
        --entry-file "$root/packages/actrium/index-system.tsx" `
        --platform windows --dev false --bundle-output system.windows.bundle `
        --sourcemap-output system.windows.bundle.map --assets-dest assets --max-workers 2
}
finally {
    Pop-Location
}
```

The source map should list Windows renderer modules and one
`react/cjs/react.production.js` source. Win32/Fabric hosting, the QuickJS
JSI module, and a running Echo Service require separate runtime checks.
