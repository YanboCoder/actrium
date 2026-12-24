# Windows ACTR rendering Helper

`Build.ps1` builds the Win32 Fabric Helper and its offline Host bundle.
Run it from a Visual Studio x64 developer PowerShell with the Universal
Windows Platform Build Tools, v143 C++ UWP tools, and v143 C++ ATL
installed. Node.js, CMake, and the repository's JavaScript dependencies
are also required. These are the VS 2022 prerequisites; on a Visual Studio
2026 environment pass `-VisualStudio 2026` to build with the v145 toolset
and the `Visual Studio 18 2026` CMake generator instead.
The Helper builds RNW 0.81.4 from source with the TextInput DPI fix for
IME candidate placement. The build workspace is reused on later runs.

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File windows/rnw/Build.ps1
# Visual Studio 2026:
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File windows/rnw/Build.ps1 -VisualStudio 2026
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

## Hermes date formatting

When updating Hermes, run the strict-mode regression with the x64 CLI from
the same Microsoft.JavaScript.Hermes NuGet package as the Helper.

```powershell
./windows/tests/rnw/Test-Intl.ps1 -Hermes '<package-root>/tools/native/release/x64/hermes.exe'
```

The test stubs the native renderer. Also start the rebuilt Helper and check
both deadlines in Discovery (node details and Show evidence). Verify that
`Host.tsx` loads `intl-runtime` first and that `regionalLocale()` returns the
Windows regional format.

## Local Windows x64 installer

Use a short checkout path to keep RNW build paths within Windows limits.
Install the VS 2022 components above, the Windows 11 SDK (10.0.26100.0),
Git, Rust (MSVC), protoc, .NET 8, Node.js with npm, pnpm 9.15.9, CMake,
Perl and Inno Setup 6. Run from the repository root in PowerShell:

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File scripts/actrium/build-windows.ps1
```

The script reads the workspace version from `actrium-core`, builds the patched
C# generators, packages the app, runs the Core FFI probe and writes
`dist/windows/Actrium_v<version>_windows-x64-setup.exe`. It replaces the
unsigned installer for that version without installing or publishing it.
Local packaging starts the Rust libraries alongside dependency installation,
binding generator preparation and the renderer build. Each concurrent Cargo
build uses half the logical processors (at least one job). Both libraries
and the renderer must build successfully before C# binding generation.
Keep `target/` between runs to reuse the generators and native builds.

Release CI runs the same entry point from the workflow checkout against
the selected source commit. It supplies the version and installer name,
builds RNW and Rust serially with a short, non-incremental RNW workspace, and keeps
the payload for the install check. CI handles checksums and publication.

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

### Guest keyboard shortcuts

The library probe sends a message directly to the Host. To also exercise
the Helper's keyboard handler, use a signed Guest with an editable field.
Keep the Guest focused when pressing each shortcut.

1. Type `abc`, press Ctrl+A and type `x`. Only the field should change to `x`.
2. Press Ctrl+L. The address bar should select the current Guest address.
3. Click the field again and press Ctrl+T. Exactly one blank tab should open
   with an empty, focused address bar.
4. Close the blank tab, click the Guest field and press Ctrl+Shift+A.
   Verify that tab overview opens and Escape returns to the Guest.

## Run from source

Set up the Visual Studio x64 build environment and install both patched
generators from the [FFI probe instructions](../tests/ffi/README.md). Start the
WinForms app from the repository root in its Debug configuration:

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File scripts/actrium/run-windows.ps1
```

On first launch or after pulling dependency or patch changes, pass `--init`
before any app arguments. This uses `npx.cmd` to install the locked runtime
dependencies with pnpm 9.15.9 and forces a local Helper and bundle rebuild,
even when `ACTRIUM_WINDOWS_RNW_HELPER` is set. Portable builds cannot use `--init`.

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
sh scripts/actrium/run-windows.sh --init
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
dynamic tab title. Windows renders the Guest's full Markdown with the SupraMark
React Native component. The Helper loads the parser and native diagram modules
from the Windows libraries shipped in the SupraMark npm packages. Check headings, lists, tables, and code, inline `$...$`
math, math between standalone `$$` lines, and `:::weather` cards with supplied
YAML or JSON data. Its local engines support `echarts`, `vega`, `vega-lite`, `chart`, `chartjs`, `dot`,
`graphviz`, `d2`, `mermaid`, and basic `plantuml` declarations and relationships.
Closed fences render as they arrive. Pass `sourceState="complete"` to render an
unclosed final fence. Other PlantUML syntax appears as source.
Drag with the primary mouse button to select text across paragraphs in a
Markdown document. Press `Ctrl+C` to copy the selected plain text.

Speech playback and recognition are deferred. Signed Guests that declare
these capabilities can open. A call to unavailable playback or recognition
shows a short notice in the tab and reports the error to the Guest.

Open a second tab of the same signed package, then one with a different
fingerprint. The [group smoke test](../tests/rnw/smoke/README.md) reports the
Tab-to-PID mapping and verifies reattachment and recovery. The
[suspension probe](../tests/rnw/hwnd/README.md) keeps the Helper process
alive while pausing its UI thread so focus and recovery can be checked.
