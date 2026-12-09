# Windows ACTR rendering Helper

`Build.ps1` builds the Win32 Fabric Helper and its offline Host bundle.
Run it from a Visual Studio x64 developer PowerShell with the Universal
Windows Platform Build Tools, v143 C++ UWP tools, and v143 C++ ATL
installed. Node.js, CMake, and the repository's JavaScript dependencies
are also required.
The Helper builds RNW 0.81.4 from source with the TextInput DPI fix for
IME candidate placement. The build workspace is reused on later runs.

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File windows/rnw/Build.ps1
```

For a portable layout, place the Helper's output directory under `rnw`
beside `Actrium.exe`. The Host defaults to `rnw/ActriumRnwHelper.exe`.

For development and smoke tests, set `ACTRIUM_WINDOWS_RNW_HELPER` to the
absolute executable path printed by the build. The override is supported in
Debug and Release because the Windows renderer smoke test runs in Release.
The Host launches the selected executable with the current user's privileges,
so set this variable only in a trusted launch environment and point it to a
Helper build you trust.

The Host accepts packages and owns navigation, permissions and Service
sessions. The renderer protocol assigns each view a Tab ID and generation.
The open command carries its verified launch properties. The separate attach
command supplies a validated parent window. Window positioning, visibility
and focus belong to `IActrTabPresentation` and its child-window implementation.

The existing HWND responsiveness probe documents the input queue limitation
when the Helper's UI thread is suspended. A signed Keel V1 fixture has
rendered a first frame through the WinForms startup file route.
[Child-window test](../tests/rnw/hwnd/README.md)

## Portable Windows build

Run `windows/packaging/package-rnw.ps1` from an x64 developer PowerShell
with Rust, protoc, .NET 8, Node.js and CMake. Supply the patched C#
generators described in the [FFI probe instructions](../tests/ffi/README.md).

```powershell
$packageOptions = @{
    CoreBindgen = 'target/windows-bindgen/core-patched/bin/uniffi-bindgen-cs.exe'
    RuntimeBindgen = 'target/windows-bindgen/runtime-patched/bin/uniffi-bindgen-cs.exe'
    OutputDirectory = 'target/actrium-portable'
}
& windows/packaging/package-rnw.ps1 @packageOptions
```

Run `Actrium.exe` from the output directory. It includes the .NET desktop
runtime and the local RNW dependencies. Web pages require the system
WebView2 Runtime. The folder includes no signing keys or preset Realm
credentials. For manual acceptance, add a trusted public key and open a
signed Guest package. Use its input field to test Chinese IME. Verify
history and bookmarks from the WinForms menu.

## Run from source

Set up the Visual Studio x64 build environment and install both patched
generators from the [FFI probe instructions](../tests/ffi/README.md). Start the
WinForms app from the repository root in its Debug configuration:

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File scripts/actrium/run-windows.ps1
```

Restart the launcher after editing source. Cargo and .NET use incremental
builds. The launcher builds the native Helper when its inputs change and
regenerates the Host bundle when its JavaScript inputs change. Use
`-RebuildRenderer` to rerun both renderer build steps after changing the build
tools or installed dependencies. `-Configuration Release` selects the WinForms
Release configuration. For a separate debugging profile, pass an absolute path
to `--user-data-root` after `--`.

Set `ACTRIUM_WINDOWS_RNW_HELPER` to use a specific, already built Helper and its
adjacent bundle. Use `-PortableDirectory` to launch an existing portable build.
Git Bash supports the same source launch and `--portable-dir` for an existing
build.

```sh
sh scripts/actrium/run-windows.sh
sh scripts/actrium/run-windows.sh --portable-dir target/actrium-portable -- --url about:history
```

Pass Actrium arguments such as `--url` and `--user-data-root` after `--`.

## Signed Guest acceptance

Open the Realm link in the address bar, or paste its invite into the address
bar when the device has yet to join. This requires a reachable signed Profile
and an active Service. To exercise a Guest locally, open its signed archive
with **Open File**. Place the verified Publisher package key
in an isolated profile's `trusted-keys.json`; the local file route does not
create a Realm Service session.

```powershell
& '<portable-output>/Actrium.exe' --user-data-root '<absolute-test-profile>'
Get-Process ActriumRnwHelper | Select-Object Id, Path
```

For a signed package with these capabilities, use the Chinese IME in its
input, open the native menus and check that the clipboard, file picker and
save dialog prompt for the active tab. Check packaged images and the
dynamic tab title. Windows uses its Fabric SVG renderer and renders Markdown
headings, lists, tables, and code. Diagram fences appear as source.

Speech playback and recognition are deferred. Signed Guests that declare
these capabilities can open. A call to unavailable playback or recognition
shows a short notice in the tab and reports the error to the Guest.

Open a second tab of the same signed package, then one with a different
fingerprint. The [group smoke test](../tests/rnw/smoke/README.md) reports the
Tab-to-PID mapping and verifies reattachment and recovery. The
[suspension probe](../tests/rnw/hwnd/README.md) keeps the Helper process
alive while pausing its UI thread so focus and recovery can be checked.
