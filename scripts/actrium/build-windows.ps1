# Local builds need no arguments. Release keeps the payload for installation verification.
param(
    [string] $SourceDirectory = (Join-Path $PSScriptRoot '../..'),
    [ValidatePattern('^[0-9]+\.[0-9]+\.[0-9]+\z')] [string] $Version,
    [string] $AssetName,
    [string] $ReleaseDirectory
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath $SourceDirectory).Path
$release = [bool]$ReleaseDirectory
if ($release) {
    $ReleaseDirectory = (Resolve-Path -LiteralPath $ReleaseDirectory).Path
    $escaped = [regex]::Escape($Version)
    if (-not $Version -or $AssetName -cnotmatch "^Actrium_(v$escaped|windows-$escaped-alpha\.[1-9][0-9]*)_windows-x64-setup\.exe\z") {
        throw 'The Release installer name must match the official or snapshot version.'
    }
} elseif ($Version -or $AssetName) {
    throw 'Supply Version, AssetName and ReleaseDirectory together.'
}
$work = if ($release) { $ReleaseDirectory } else { Join-Path $repo 'target' }
$timer = [Diagnostics.Stopwatch]::StartNew()

function Invoke-Checked([string] $command, [string[]] $arguments) {
    & $command @arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$command failed with exit code $LASTEXITCODE." }
}

function Get-Bindgen([string] $tag, [string] $patchName, [switch] $ZeroContext) {
    $patch = (Resolve-Path "windows/tests/ffi/$patchName").Path
    $key = (Get-FileHash -LiteralPath $patch).Hash
    $root = Join-Path $work "windows-bindgen/$tag-$key"
    $exe = Join-Path $root 'bin/uniffi-bindgen-cs.exe'
    if (Test-Path -LiteralPath $exe -PathType Leaf) {
        Write-Host "Reusing $tag"
        return $exe
    }

    $source = Join-Path $work "bindgen-$([guid]::NewGuid())"
    try {
        Invoke-Checked git @('clone', '--depth', '1', '--branch', $tag,
            'https://github.com/NordSecurity/uniffi-bindgen-cs.git', $source)
        $options = @('-C', $source, 'apply')
        if ($ZeroContext) { $options += '--unidiff-zero' }
        Invoke-Checked git ($options + $patch)
        $install = @('install', '--locked', '--path', "$source/bindgen", '--root', $root)
        if ($rustBuild) { $install += @('--jobs', $jobs) }
        Invoke-Checked cargo $install
        return (Resolve-Path -LiteralPath $exe).Path
    }
    finally {
        if (Test-Path -LiteralPath $source) { Remove-Item -LiteralPath $source -Recurse -Force }
    }
}

function Initialize-Build {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'Visual Studio x64 C++ tools are required.' }
    & "$vs/Common7/Tools/Launch-VsDevShell.ps1" -Arch amd64 -HostArch amd64 -SkipAutomaticLocation
    # Support portable tools without changing the user's PATH permanently.
    foreach ($pattern in 'windows-tools/cmake-*/bin', 'windows-tools/strawberry-perl-*/perl/bin',
                         'tools/node_modules/.bin', 'tools/inno') {
        $directory = Get-Item -Path "$repo/target/$pattern" -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($directory) { $env:Path += ";$($directory.FullName)" }
    }
    foreach ($tool in 'git.exe', 'cargo.exe', 'dotnet.exe', 'node.exe', 'npm.cmd', 'pnpm.cmd', 'protoc.exe', 'cmake.exe') {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) { throw "Add $tool to PATH before packaging." }
    }
    $inno = 'Inno Setup 6/ISCC.exe'
    if (-not (Get-Command iscc.exe -ErrorAction SilentlyContinue) -and
        -not (Test-Path "$env:LOCALAPPDATA/Programs/$inno") -and
        -not (Test-Path "${env:ProgramFiles(x86)}/$inno") -and
        -not (Test-Path "$env:ProgramFiles/$inno")) { throw 'Install Inno Setup 6 before packaging.' }
}

function New-Installer {
    Write-Host "Preparing Actrium $Version dependencies"
    Invoke-Checked pnpm.cmd @('--filter', '@actrium/runtime', 'install', '--frozen-lockfile', '--ignore-scripts')
    $core = Get-Bindgen 'v0.10.0+v0.29.4' 'uniffi-0.29-jagged-arrays.patch' -ZeroContext
    $runtime = Get-Bindgen 'v0.11.0+v0.31.0' 'uniffi-0.31-async-callbacks.patch'
    Write-Host "Dependencies ready at $($timer.Elapsed)"
    $options = @{}
    if ($release) {
        $payload = Join-Path $work 'actrium-payload'
        # Keep RNW MSBuild copy paths below MAX_PATH on hosted runners.
        $options.RendererWorkspace = Join-Path $work 'rnw'
    } else {
        $payload = Join-Path $work "payload-$([guid]::NewGuid())"
        $options.Incremental = $true
        $options.RustBuild = $rustBuild
    }
    try {
        & ./windows/packaging/package-rnw.ps1 -CoreBindgen $core -RuntimeBindgen $runtime @options `
            -OutputDirectory $payload -Version $Version
        Write-Host "Application ready at $($timer.Elapsed)"
        & ./windows/tests/ffi/verify.ps1 -CoreBindgen $core -CoreLibrary "$payload/actrium_core.dll"
        $setup = & ./windows/packaging/build-installer.ps1 -PublishDirectory $payload `
            -OutputDirectory (Join-Path $work 'actrium-installer-build') -Version $Version
        $dist = (New-Item -ItemType Directory -Force -Path "$repo/dist/windows").FullName
        $file = Join-Path $dist $AssetName
        Move-Item -LiteralPath $setup -Destination $file -Force
        Write-Host "Installer: $file"
    }
    finally {
        if (-not $release -and (Test-Path -LiteralPath $payload)) { Remove-Item -LiteralPath $payload -Recurse -Force }
    }
}

$previousPath = $env:Path
$rustBuild = $null
Push-Location -LiteralPath $repo
try {
    Initialize-Build
    if (-not $release) {
        $id = & cargo pkgid --locked -p actrium-core
        if ($LASTEXITCODE -ne 0 -or $id -notmatch '[#@](\d+\.\d+\.\d+)$') {
            throw "Cannot determine actrium-core version from '$id'."
        }
        $Version = $Matches[1]
        $AssetName = "Actrium_v${Version}_windows-x64-setup.exe"
        # Split the CPU budget between Cargo and the foreground generators / renderer.
        $jobs = [Math]::Max(1, [int][Math]::Floor([Environment]::ProcessorCount / 2))
        $rustBuild = & ./windows/packaging/build-rust.ps1 -BackgroundJobs $jobs
    }
    New-Installer
    Write-Host "Total time: $($timer.Elapsed)"
}
finally {
    $env:Path = $previousPath
    Pop-Location
    if ($rustBuild) {
        if (-not $rustBuild.HasExited) {
            # A foreground step failed or was cancelled. Stop only our Cargo tree.
            & "$env:SystemRoot/System32/taskkill.exe" /PID $rustBuild.Id /T /F | Out-Host
            if ($LASTEXITCODE -ne 0 -and -not $rustBuild.HasExited) {
                throw "Could not stop the Rust build (PID $($rustBuild.Id))."
            }
        }
        $rustBuild.Dispose()
    }
}
