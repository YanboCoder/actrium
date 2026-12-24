param([ValidateRange(1, 2147483647)] [int] $BackgroundJobs)

$ErrorActionPreference = 'Stop'
$arguments = @('build', '--locked', '--release', '-p', 'actrium-core', '-p', 'libactr',
    '--lib', '--features', 'actrium-core/guest-storage-sqlcipher')

if ($BackgroundJobs) {
    # Inherit the developer shell and stream compiler output to the same console.
    $start = New-Object System.Diagnostics.ProcessStartInfo
    $start.FileName = (Get-Command cargo.exe).Source
    $start.WorkingDirectory = $PWD.Path
    $start.UseShellExecute = $false
    $start.Arguments = ($arguments + @('--target-dir', 'target', '--jobs', $BackgroundJobs)) -join ' '
    return [System.Diagnostics.Process]::Start($start)
}

& cargo @arguments --target-dir (Join-Path $PWD 'target')
if ($LASTEXITCODE -ne 0) { throw "cargo failed with exit code $LASTEXITCODE." }
