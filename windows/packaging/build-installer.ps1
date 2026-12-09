[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $PublishDirectory,
    [Parameter(Mandatory)] [string] $OutputDirectory,
    [Parameter(Mandatory)] [ValidatePattern('^\d+\.\d+\.\d+$')] [string] $Version,
    [string] $Runtime = 'win-x64',
    [switch] $SkipWebView2Bootstrapper,
    [switch] $AllowMissingInnoSetup
)

$ErrorActionPreference = 'Stop'
$publishDir = (Resolve-Path -LiteralPath $PublishDirectory).Path
$distRoot = (New-Item -ItemType Directory -Path $OutputDirectory -Force).FullName

$isccCandidates = @(
    (Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe'),
    (Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe'),
    (Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe')
)
$iscc = $null
foreach ($candidate in $isccCandidates) {
    if ($candidate -and (Test-Path -LiteralPath $candidate)) { $iscc = $candidate; break }
}
if (-not $iscc) {
    $command = Get-Command iscc -ErrorAction SilentlyContinue
    if ($command) { $iscc = $command.Source }
}
if (-not $iscc) {
    if ($AllowMissingInnoSetup) {
        Write-Warning 'Inno Setup 6 (ISCC.exe) is not installed; produced the portable zip only.'
        return
    }
    throw 'Inno Setup 6 (ISCC.exe) is required to build the installer.'
}
Write-Host "using Inno Setup compiler at $iscc"

# WebView2 Evergreen bootstrapper (~2 MB): embedded into the installer and run
# only when the runtime is missing on the target machine. Official permalink,
# always serves the current bootstrapper.
$bootstrapperPath = Join-Path $distRoot 'MicrosoftEdgeWebView2Setup.exe'
$withBootstrapper = $false
if ($SkipWebView2Bootstrapper) {
    Write-Host 'WebView2 bootstrapper download skipped by request; installer will not embed it'
} else {
    if (-not (Test-Path -LiteralPath $bootstrapperPath)) {
        Write-Host 'downloading WebView2 Evergreen bootstrapper'
        $download = "$bootstrapperPath.download"
        Invoke-WebRequest -UseBasicParsing -Uri 'https://go.microsoft.com/fwlink/p/?LinkId=2124703' -OutFile $download
        Move-Item -LiteralPath $download -Destination $bootstrapperPath
    } else {
        Write-Host 'reusing previously downloaded WebView2 bootstrapper'
    }
    $withBootstrapper = $true
}

$issScript = Join-Path $PSScriptRoot 'actrium-installer.iss'
$setupBaseName = "Actrium-$version-$Runtime-setup"
$isccArgs = @(
    "/DAppVersion=$version",
    "/DPublishDir=$publishDir",
    "/O$distRoot",
    "/F$setupBaseName"
)
if ($withBootstrapper) {
    $isccArgs += "/DBootstrapperPath=$bootstrapperPath"
}

Write-Host "compiling installer $setupBaseName.exe"
& $iscc /Q @isccArgs $issScript | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "ISCC failed with exit code $LASTEXITCODE"
}
$setupPath = Join-Path $distRoot "$setupBaseName.exe"
$setupSize = (Get-Item -LiteralPath $setupPath).Length
Write-Host ("installer ready: {0} ({1:N0} bytes)" -f $setupPath, $setupSize)
Write-Output $setupPath
