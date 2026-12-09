$ErrorActionPreference = 'Stop'
$portableDirectory = $null
$configuration = 'Debug'
$rebuildRenderer = $false
$index = 0
:launcherOptions while ($index -lt $args.Count) {
    switch ($args[$index]) {
        '-PortableDirectory' {
            $portableDirectory = $args[++$index]
            if (-not $portableDirectory) { throw 'Pass a directory after -PortableDirectory.' }
        }
        '-Configuration' {
            $configuration = $args[++$index]
            if ($configuration -notin @('Debug', 'Release')) { throw 'Pass Debug or Release after -Configuration.' }
        }
        '-RebuildRenderer' { $rebuildRenderer = $true }
        '--' { $index++; break launcherOptions }
        default { break launcherOptions }
    }
    $index++
}
$appArguments = @($args | Select-Object -Skip $index)

if ($PortableDirectory) {
    $executable = Join-Path (Resolve-Path -LiteralPath $PortableDirectory).Path 'Actrium.exe'
    & $executable @appArguments
    exit $LASTEXITCODE
}

Import-Module (Join-Path $PSHOME 'Modules/Microsoft.PowerShell.Utility/Microsoft.PowerShell.Utility.psd1')

$repo = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$target = Join-Path $repo 'target'

function Resolve-Bindgen([string] $override, [string] $name) {
    $path = $override
    if (-not $path) { $path = Join-Path $target "windows-bindgen/$name/bin/uniffi-bindgen-cs.exe" }
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Binding generator is missing at '$path'. See windows/tests/ffi/README.md."
    }
    (Resolve-Path -LiteralPath $path).Path
}

function Invoke-Checked([string] $command, [string[]] $arguments) {
    & $command @arguments
    if ($LASTEXITCODE -ne 0) { throw "$command failed with exit code $LASTEXITCODE." }
}

function Update-File([string] $source, [string] $destination) {
    if ((Test-Path -LiteralPath $destination -PathType Leaf) -and
        (Get-FileHash -LiteralPath $source).Hash -eq (Get-FileHash -LiteralPath $destination).Hash) {
        return
    }
    Copy-Item -LiteralPath $source -Destination $destination -Force
}

function Update-Bindings([string] $generator, [string] $output, [string[]] $arguments) {
    $directory = (New-Item -Path (Split-Path -Parent $output) -ItemType Directory -Force).FullName
    $generated = (New-Item -Path (Join-Path $directory ([guid]::NewGuid().ToString())) -ItemType Directory).FullName
    $file = Join-Path $generated (Split-Path -Leaf $output)
    try {
        Invoke-Checked $generator (@('--no-format', '--out-dir', $generated) + $arguments)
        Update-File $file $output
    }
    finally {
        Remove-Item -LiteralPath $file -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $generated
    }
}

$cargo = (Get-Command cargo.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
if (-not $cargo) { $cargo = Join-Path $env:USERPROFILE '.cargo/bin/cargo.exe' }
$dotnet = (Get-Command dotnet.exe -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1).Source
if (-not $dotnet) { $dotnet = Join-Path $env:ProgramFiles 'dotnet/dotnet.exe' }
foreach ($tool in $cargo, $dotnet) {
    if (-not (Test-Path -LiteralPath $tool -PathType Leaf)) { throw "Required Windows build tool is missing at '$tool'." }
}

$coreGenerator = Resolve-Bindgen $env:ACTRIUM_WINDOWS_CORE_BINDGEN 'core-patched'
$runtimeGenerator = Resolve-Bindgen $env:ACTRIUM_WINDOWS_RUNTIME_BINDGEN 'runtime-patched'
$helper = $env:ACTRIUM_WINDOWS_RNW_HELPER
if ($RebuildRenderer -or -not $helper) {
    $helper = & (Join-Path $repo 'windows/rnw/Build.ps1') -Incremental -Force:$RebuildRenderer
}
$helper = (Resolve-Path -LiteralPath $helper).Path
if (-not (Test-Path -LiteralPath $helper -PathType Leaf)) { throw "Missing Windows ACTR renderer executable at '$helper'." }
if (-not (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $helper) 'Bundle/actrium.windows.bundle') -PathType Leaf)) {
    throw "Windows ACTR renderer bundle is missing beside '$helper'."
}

$core = Join-Path $target 'windows-bindgen/client-core/actrium_core.cs'
$runtime = Join-Path $target 'windows-bindgen/client-runtime/actr.cs'
$actr = Join-Path $target 'release/actr.dll'
$previousHelper = $env:ACTRIUM_WINDOWS_RNW_HELPER
$previousCargo = $env:CARGO
Push-Location -LiteralPath $repo
try {
    Invoke-Checked $cargo @('build', '--locked', '--release', '--lib', '--target-dir', $target,
        '--package', 'actrium-core', '--package', 'libactr')
    Update-Bindings $coreGenerator $core @('--config', 'windows/tests/ffi/core-bindings.toml',
        'crates/actrium-core/src/actrium_core.udl')
    if (-not $env:CARGO) { $env:CARGO = $cargo }
    Update-Bindings $runtimeGenerator $runtime @('--library', '--crate', 'actr',
        '--config', 'windows/tests/ffi/runtime-bindings.toml', $actr)
    Update-File (Join-Path $target 'release/actrium_core.dll') 'windows/native/actrium_core.dll'
    Update-File $actr 'windows/native/actr.dll'

    $env:ACTRIUM_WINDOWS_RNW_HELPER = $helper
    & $dotnet run --project windows/Actrium.Windows.csproj --configuration $Configuration `
        "-p:CoreBindingsFile=$core" "-p:RuntimeBindingsFile=$runtime" -- @appArguments
    exit $LASTEXITCODE
}
finally {
    $env:ACTRIUM_WINDOWS_RNW_HELPER = $previousHelper
    $env:CARGO = $previousCargo
    Pop-Location
}
