param(
    [Parameter(Mandatory)] [string] $CoreBindgen,
    [Parameter(Mandatory)] [string] $RuntimeBindgen,
    [string] $Cmake = 'cmake',
    [string] $WindowsSdkVersion = '10.0.26100.0',
    [string] $OutputDirectory,
    [string] $RendererWorkspace,
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string] $Version
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$coreGenerator = (Resolve-Path -LiteralPath $CoreBindgen).Path
$runtimeGenerator = (Resolve-Path -LiteralPath $RuntimeBindgen).Path
if (-not $OutputDirectory) {
    $stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
    $OutputDirectory = Join-Path $repo "target/actrium-portable-$stamp"
}
if (Test-Path -LiteralPath $OutputDirectory) {
    throw "Choose a new output directory: $OutputDirectory"
}
$destination = (New-Item -Path $OutputDirectory -ItemType Directory).FullName

function Invoke-Checked([string] $command, [string[]] $arguments) {
    & $command @arguments
    if ($LASTEXITCODE -ne 0) { throw "$command failed with exit code $LASTEXITCODE." }
}

Push-Location -LiteralPath $repo
try {
    $target = Join-Path $repo 'target'
    $helperOptions = @{ Cmake = $Cmake; WindowsSdkVersion = $WindowsSdkVersion }
    if ($RendererWorkspace) { $helperOptions.Workspace = $RendererWorkspace }
    $helperExecutable = & (Join-Path $repo 'windows/rnw/Build.ps1') @helperOptions | Select-Object -Last 1
    $helperOutput = Split-Path -Parent (Resolve-Path -LiteralPath $helperExecutable).Path

    Invoke-Checked cargo @('build', '--locked', '--release', '-p', 'actrium-core', '-p', 'libactr',
        '--lib', '--target-dir', $target)
    $commonBindings = Join-Path $repo 'windows/tests/ffi'
    $core = Join-Path $target 'windows-rnw-package/core'
    $runtime = Join-Path $target 'windows-rnw-package/runtime'
    $native = Join-Path $target 'release'
    Invoke-Checked $coreGenerator @('--no-format', '--out-dir', $core,
        '--config', (Join-Path $commonBindings 'core-bindings.toml'),
        (Join-Path $repo 'crates/actrium-core/src/actrium_core.udl'))
    Invoke-Checked $runtimeGenerator @('--no-format', '--out-dir', $runtime, '--library', '--crate', 'actr',
        '--config', (Join-Path $commonBindings 'runtime-bindings.toml'), (Join-Path $native 'actr.dll'))

    $publishArguments = @('publish', (Join-Path $repo 'windows/Actrium.Windows.csproj'),
        '--configuration', 'Release', '--runtime', 'win-x64', '--self-contained', 'true',
        '--output', $destination, "-p:CoreBindingsFile=$core/actrium_core.cs", "-p:RuntimeBindingsFile=$runtime/actr.cs")
    if ($Version) { $publishArguments += "-p:Version=$Version" }
    Invoke-Checked dotnet $publishArguments
    Copy-Item -LiteralPath (Join-Path $native 'actrium_core.dll'), (Join-Path $native 'actr.dll') -Destination $destination -Force

    $helperDestination = (New-Item -Path (Join-Path $destination 'rnw') -ItemType Directory).FullName
    foreach ($entry in Get-ChildItem -LiteralPath $helperOutput -Force) {
        if ($entry.Extension -eq '.pdb' -or $entry.Name -eq 'sourcemaps') { continue }
        Copy-Item -LiteralPath $entry.FullName -Destination $helperDestination -Recurse
    }
    foreach ($file in 'Actrium.exe', 'actrium_core.dll', 'actr.dll', 'rnw/ActriumRnwHelper.exe',
        'rnw/Microsoft.ReactNative.dll', 'rnw/hermes.dll', 'rnw/Bundle/actrium.windows.bundle') {
        if (-not (Test-Path -LiteralPath (Join-Path $destination $file))) {
            throw "Missing portable application file: $file"
        }
    }
    Write-Output "Launch $(Join-Path $destination 'Actrium.exe')"
}
finally {
    Pop-Location
}
