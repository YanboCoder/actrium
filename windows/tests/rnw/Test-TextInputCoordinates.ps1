param([Parameter(Mandatory)] [string] $RnwSource)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../../..')).Path
$source = Join-Path $RnwSource 'Microsoft.ReactNative/Fabric/Composition/TextInput/WindowsTextInputComponentView.cpp'
$callbacks = [regex]::Matches([IO.File]::ReadAllText((Resolve-Path -LiteralPath $source).Path),
    '(?ms)^  BOOL Tx(?:ScreenToClient|ClientToScreen)\(LPPOINT lppt\) override \{.*?^  \}')
if ($callbacks.Count -ne 2) { throw 'Expected both RNW text host coordinate callbacks.' }

# Compile the actual pinned RNW callbacks with a small model of the view layout.
# The old code fails the detached case without crashing the test process.
$fixture = @'
#include <stdexcept>
#include <cstdio>
using BOOL = int;
using LONG = long;
constexpr BOOL FALSE = 0;
namespace winrt::Windows::Foundation { struct Point { float X, Y; }; }
using winrt::Windows::Foundation::Point;
struct POINT { LONG x, y; };
using LPPOINT = POINT*;
struct TextHost {
  virtual BOOL TxScreenToClient(LPPOINT pt) = 0;
  virtual BOOL TxClientToScreen(LPPOINT pt) = 0;
};
struct RootView {
  bool connected = true;
  bool ReactNativeIsland() const { return connected; }
  Point ConvertScreenToLocal(Point pt) const { return {(pt.X - 30) / 1.5f, (pt.Y - 45) / 1.5f}; }
  Point ConvertLocalToScreen(Point pt) const { return {30 + pt.X * 1.5f, 45 + pt.Y * 1.5f}; }
};
struct InputView {
  struct { float pointScaleFactor = 1.5f; } m_layoutMetrics;
  RootView* root = nullptr;
  RootView* rootComponentView() const { return root; }
  Point ScreenToLocal(Point pt) const { return requireRoot().ConvertScreenToLocal(pt); }
  Point LocalToScreen(Point pt) const { return requireRoot().ConvertLocalToScreen(pt); }
  const RootView& requireRoot() const {
    if (!root || !root->connected) throw std::runtime_error("coordinate lookup reached a detached view");
    return *root;
  }
};
struct CompTextHost : TextHost {
  explicit CompTextHost(InputView* outer) : m_outer(outer) {}
  InputView* m_outer;
@CALLBACKS@
};

int main() {
  try {
    RootView root;
    InputView input;
    CompTextHost host(&input);
    input.root = &root;
    POINT point{24, 36};
    if (!host.TxClientToScreen(&point) || point.x != 54 || point.y != 81)
      throw std::runtime_error("client-to-screen changed the 150% DPI mapping");
    if (!host.TxScreenToClient(&point) || point.x != 24 || point.y != 36)
      throw std::runtime_error("screen-to-client did not round-trip at 150% DPI");
    input.root = nullptr;
    if (host.TxClientToScreen(&point) || host.TxScreenToClient(&point) || point.x != 24 || point.y != 36)
      throw std::runtime_error("detached input changed the point or reported success");
    input.root = &root;
    root.connected = false;
    if (host.TxClientToScreen(&point) || host.TxScreenToClient(&point) || point.x != 24 || point.y != 36)
      throw std::runtime_error("disconnected root changed the point or reported success");
  } catch (const std::exception& error) {
    std::fprintf(stderr, "%s\n", error.what());
    return 1;
  }
}
'@
$work = (New-Item -Path (Join-Path $repo 'target/windows-rnw-coordinate-check') -ItemType Directory -Force).FullName
Push-Location -LiteralPath $work
try {
    $fixture.Replace('@CALLBACKS@', (($callbacks | ForEach-Object Value) -join [Environment]::NewLine)) |
        Set-Content -LiteralPath 'TextInputCoordinates.cpp' -Encoding utf8
    & cl.exe /nologo /EHsc /std:c++20 TextInputCoordinates.cpp /Fe:TextInputCoordinates.exe
    if ($LASTEXITCODE) { throw "Could not compile the RNW coordinate regression ($LASTEXITCODE)." }
    & .\TextInputCoordinates.exe
    if ($LASTEXITCODE) { throw "RNW coordinate regression failed ($LASTEXITCODE)." }
    Write-Output 'RNW coordinates passed for 150% DPI and detached input.'
}
finally {
    Pop-Location
}
