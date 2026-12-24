param(
    [Parameter(Mandatory)] [string] $CoreBindgen,
    [Parameter(Mandatory)] [string] $RuntimeBindgen,
    [string] $Cmake = 'cmake',
    [string] $WindowsSdkVersion = '10.0.26100.0',
    [string] $OutputDirectory,
    [string] $RendererWorkspace,
    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string] $Version,
    [switch] $Incremental,
    [System.Diagnostics.Process] $RustBuild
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
    $helperExecutable = & (Join-Path $repo 'windows/rnw/Build.ps1') @helperOptions -Incremental:$Incremental | Select-Object -Last 1
    $helperOutput = Split-Path -Parent (Resolve-Path -LiteralPath $helperExecutable).Path

    if ($RustBuild) {
        $RustBuild.WaitForExit()
        if ($RustBuild.ExitCode -ne 0) { throw "Rust build failed with exit code $($RustBuild.ExitCode)." }
    } else {
        & "$PSScriptRoot/build-rust.ps1"
    }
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
    $catalog = Join-Path $destination 'host-capability-catalog.json'
    Invoke-Checked node @((Join-Path $repo 'packages/actrium/scripts/generate-host-capability-catalog.cjs'),
        '--windows', $catalog)
    $supramarkModules = (Import-PowerShellDataFile (Join-Path $repo 'windows/rnw/SupramarkNative.psd1')).Modules
    foreach ($module in $supramarkModules) {
        $package = Join-Path $repo "packages/actrium/node_modules/@goaskaway/$($module.Package)"
        $notices = (New-Item -Path (Join-Path $helperDestination "licenses/$($module.Package)") -ItemType Directory).FullName
        Copy-Item -LiteralPath (Join-Path $package 'LICENSE'), (Join-Path $package 'LICENSES') -Destination $notices -Recurse
    }
    $hostArtifacts = Get-Content -LiteralPath (Join-Path $repo 'crates/actr-hyper/src/verifier/windows-host-artifacts.txt')
    $rendererLibraries = @('rnw/RNSVG.dll') + @($supramarkModules | ForEach-Object { "rnw/$($_.Provider).dll"; "rnw/$($_.Runtime)" })
    foreach ($library in $rendererLibraries) {
        if ($library -cnotin $hostArtifacts) { throw "Renderer library is missing from the Windows Host artifact list: $library" }
    }
    foreach ($file in @($hostArtifacts) + 'host-capability-catalog.json') {
        if (-not (Test-Path -LiteralPath (Join-Path $destination $file))) {
            throw "Missing portable application file: $file"
        }
    }
    Write-Output "Launch $(Join-Path $destination 'Actrium.exe')"
}
finally {
    Pop-Location
}
