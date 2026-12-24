# Exercise the join before binding generation without compiling the renderer.
$ErrorActionPreference = 'Stop'
$root = Join-Path $env:TEMP "Actrium packaging $([guid]::NewGuid())"
$pack = "$root/windows/packaging/package-rnw.ps1"

function Start-TestWorker([string] $program, [string] $arguments) {
    $start = New-Object System.Diagnostics.ProcessStartInfo
    $start.FileName = $program
    $start.Arguments = $arguments
    $start.WorkingDirectory = $root
    $start.UseShellExecute = $false
    return [System.Diagnostics.Process]::Start($start)
}

function Invoke-TestPackage([string] $name, [hashtable] $options) {
    & $pack -OutputDirectory "$root/$name" -CoreBindgen "$root/bindgen.ps1" -RuntimeBindgen "$root/bindgen.ps1" @options
}

function Assert-Stop([string] $name, [hashtable] $options, [string] $message) {
    try { Invoke-TestPackage $name $options }
    catch {
        if ($_.Exception.Message -ne $message) { throw }
        return
    }
    throw "Expected $name to stop at $message"
}

function cargo {
    if (!(Test-Path "$root/renderer")) { throw 'Serial Cargo ran before RNW.' }
    $expected = 'build --locked --release -p actrium-core -p libactr --lib --features actrium-core/guest-storage-sqlcipher'
    if (($args[0..($args.Count - 2)] -join ' ') -ne "$expected --target-dir") { throw "Unexpected Cargo arguments: $args" }
    # TEMP may use an 8.3 alias. Verify directory identity through a fixture file.
    if (!(Test-Path -LiteralPath (Join-Path $args[-1] 'marker'))) { throw "Unexpected target directory: $($args[-1])" }
    Set-Content "$root/serial" 'built'
    $global:LASTEXITCODE = 0
}

try {
    New-Item -ItemType Directory -Path "$root/windows/packaging", "$root/windows/rnw" -Force | Out-Null
    New-Item -ItemType File -Path "$root/target/marker" -Force | Out-Null
    Copy-Item "$PSScriptRoot/../../packaging/*.ps1" "$root/windows/packaging"
    Set-Content "$root/windows/rnw/Build.ps1" @'
Set-Content "$PWD/renderer" 'ready'
Write-Output "$PWD/renderer"
'@
    Set-Content "$root/bindgen.ps1" @'
if (!(Test-Path "$PWD/serial") -and !(Test-Path "$PWD/rust-ready")) { throw 'Bindings started too early.' }
throw 'Bindings reached'
'@
    Assert-Stop 'release' @{} 'Bindings reached'
    Remove-Item "$root/serial", "$root/renderer"
    Set-Content "$root/worker.ps1" @'
for ($i = 0; $i -lt 100; $i++) {
    if (Test-Path "$PSScriptRoot/renderer") {
        Set-Content "$PSScriptRoot/rust-ready" 'ready'
        exit 0
    }
    Start-Sleep -Milliseconds 100
}
exit 42
'@
    $worker = Start-TestWorker 'powershell.exe' '-NoProfile -ExecutionPolicy RemoteSigned -File worker.ps1'
    Assert-Stop 'parallel' @{ RustBuild = $worker } 'Bindings reached'
    if (Test-Path "$root/serial") { throw 'Cargo ran twice.' }
    $failed = Start-TestWorker 'cmd.exe' '/d /c exit 17'
    Assert-Stop 'failure' @{ RustBuild = $failed } 'Rust build failed with exit code 17.'
    Write-Host 'Serial order, parallel join and Rust failure propagation passed.'
}
finally {
    foreach ($process in $worker, $failed) {
        if ($process) { $process.WaitForExit(); $process.Dispose() }
    }
    Remove-Item -LiteralPath $root -Recurse -Force
}
