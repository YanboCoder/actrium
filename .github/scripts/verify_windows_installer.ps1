[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Installer,
    [Parameter(Mandatory)] [string] $Payload,
    [Parameter(Mandatory)] [string] $Version
)

$ErrorActionPreference = 'Stop'
$installed = Join-Path $env:RUNNER_TEMP 'actrium-install-verification'
$log = Join-Path $env:RUNNER_TEMP 'actrium-install.log'
$arguments = "/VERYSILENT /SP- /SUPPRESSMSGBOXES /NORESTART /NOICONS /DIR=""$installed"" /LOG=""$log"""
$process = Start-Process -FilePath $Installer -ArgumentList $arguments -WindowStyle Hidden -PassThru -Wait
if ($process.ExitCode -ne 0) {
    if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log }
    throw "Actrium installer exited with code $($process.ExitCode)."
}

foreach ($file in 'Actrium.exe', 'actrium_core.dll', 'actr.dll', 'WebView2Loader.dll',
    'rnw/ActriumRnwHelper.exe', 'rnw/Microsoft.ReactNative.dll', 'rnw/hermes.dll', 'rnw/Bundle/actrium.windows.bundle') {
    $sourceHash = (Get-FileHash -LiteralPath (Join-Path $Payload $file)).Hash
    $installedHash = (Get-FileHash -LiteralPath (Join-Path $installed $file)).Hash
    if ($installedHash -ne $sourceHash) { throw "Installed file differs from the build: $file" }
}

$app = Get-Item -LiteralPath (Join-Path $installed 'Actrium.exe')
$versionPattern = '^' + [regex]::Escape($Version) + '($|\+)'
if ($app.VersionInfo.ProductVersion -notmatch $versionPattern) {
    throw "Installed Actrium.exe has version $($app.VersionInfo.ProductVersion), expected $Version."
}
