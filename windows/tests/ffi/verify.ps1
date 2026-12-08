param(
    [Parameter(Mandatory)] [string] $CoreBindgen,
    [Parameter(Mandatory)] [string] $CoreLibrary,
    [string] $RuntimeBindgen,
    [string] $RuntimeLibrary,
    [string] $GuestBundle
)

$ErrorActionPreference = 'Stop'
if ([bool]$RuntimeBindgen -ne [bool]$RuntimeLibrary) {
    throw 'Supply both RuntimeBindgen and RuntimeLibrary to test libactr.'
}

function Invoke-Checked($command, $arguments) {
    & $command @arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$command failed with exit code $LASTEXITCODE."
    }
}

$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../../..')).Path
$coreBindgenPath = (Resolve-Path -LiteralPath $CoreBindgen).Path
$coreLibraryPath = (Resolve-Path -LiteralPath $CoreLibrary).Path
$target = Join-Path $repo 'target/windows-ffi-probe'
$coreSources = Join-Path $target 'core'
$dotnetArgs = @(
    'build', (Join-Path $PSScriptRoot 'Actrium.Windows.FfiProbe.csproj'),
    '--configuration', 'Release', '--output', (Join-Path $target 'bin'),
    '-p:NuGetAudit=false',
    "-p:CoreBindingsFile=$coreSources/actrium_core.cs",
    "-p:CoreLibraryPath=$coreLibraryPath"
)

Invoke-Checked $coreBindgenPath @(
    '--config', (Join-Path $PSScriptRoot 'core-bindings.toml'),
    '--no-format', '--out-dir', $coreSources,
    (Join-Path $repo 'crates/actrium-core/src/actrium_core.udl')
)

if ($RuntimeLibrary) {
    $runtimeLibraryPath = (Resolve-Path -LiteralPath $RuntimeLibrary).Path
    $runtimeBindgenPath = (Resolve-Path -LiteralPath $RuntimeBindgen).Path
    $runtimeSources = Join-Path $target 'runtime'
    Push-Location -LiteralPath $repo
    try {
        Invoke-Checked $runtimeBindgenPath @(
            '--library', '--crate', 'actr', '--config', (Join-Path $PSScriptRoot 'runtime-bindings.toml'),
            '--no-format', '--out-dir', $runtimeSources, $runtimeLibraryPath
        )
    }
    finally {
        Pop-Location
    }
    $dotnetArgs += "-p:ActrBindingsFile=$runtimeSources/actr.cs", "-p:ActrLibraryPath=$runtimeLibraryPath"
}

$fixtures = Join-Path $target 'fixtures'
$fixtureArguments = @((Join-Path $PSScriptRoot 'make-fixtures.cjs'), $fixtures)
if ($GuestBundle) {
    $fixtureArguments += (Resolve-Path -LiteralPath $GuestBundle).Path
}
Invoke-Checked node $fixtureArguments
Invoke-Checked dotnet $dotnetArgs
Invoke-Checked dotnet @((Join-Path $target 'bin/Actrium.Windows.FfiProbe.dll'), $fixtures)
