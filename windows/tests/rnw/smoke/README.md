# ACTR Helper group smoke test

Supply a dedicated Windows data root with a `trusted-keys.json` array and
two signed Keel V1 packages with different Guest script fingerprints.
The test creates three real child views. X1 and X2 load the first package
and Y1 loads the second package.

```powershell
$env:ACTRIUM_WINDOWS_RNW_HELPER = '<absolute-path-to-ActriumRnwHelper.exe>'
$bindings = @("-p:CoreBindingsFile=<absolute-path-to-actrium_core.cs>", "-p:CoreLibraryPath=<absolute-path-to-actrium_core.dll>")
dotnet run --project windows/tests/rnw/smoke/ActrRendererSmoke.csproj --configuration Release @bindings -- <test-data-root> <first.actr> <second.actr>
```

The test verifies PID reuse, terminates the X Helper it started, and
reopens X1 with the same Tab ID and a newer generation. Y1's Helper must
remain running. The test also recreates Y1's parent HWND and verifies its
new child window belongs to the same Helper. Use the fixture source in `../guest.tsx`. The script
`windows/tests/ffi/make-fixtures.cjs` can sign the generated V1 Guest script
and capability manifest supplied as its second and third arguments.
