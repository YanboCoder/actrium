# RNW child-window responsiveness probe

Build an x64 React Native Windows 0.79.5 `cpp-app` with an offline bundle that
registers the native application's component name. An RNW `TextInput`
is sufficient. Build through the generated solution so MSBuild loads
the Fabric and prebuilt NuGet settings from `ExperimentalFeatures.props`.
Use the SDK version installed on the workstation.

```powershell
dotnet run --project windows/tests/rnw/hwnd/AttachProbe.csproj --configuration Release -- <absolute-rnw-executable-path>
```

The probe launches its own RNW process. It validates the HWND's owning PID,
embeds the window in a WinForms panel, and checks that focus is inside RNW
before measuring each operation. A separate worker pauses the RNW UI
thread for 1.8 seconds and resumes it even if the WinForms operation blocks.

| Operation | Run 1 | Run 2 |
| --- | ---: | ---: |
| Address bar focus with RNW responsive | 9 ms | 9 ms |
| Address bar focus with RNW paused | 1823 ms | 1817 ms |
| Hide embedded panel with RNW paused | 1825 ms | 1822 ms |
| Detach embedded HWND with RNW paused | 1816 ms | 1822 ms |

The operations returned when the RNW thread resumed. Windows automatically
attaches the input queues of parent and child windows across threads. This
makes keyboard focus handoff synchronous across the embedded HWND boundary.
[Microsoft's explanation of shared input queues](https://devblogs.microsoft.com/oldnewthing/20130607-00/?p=4143/)

The probe used Fabric with Hermes and SDK 10.0.26100.0. MSBuild emitted the
self-contained test executable and bundle. The optional application packaging
tasks were missing from this Visual Studio installation. Signed Guest
rendering and IME verification remain pending.
