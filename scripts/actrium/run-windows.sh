#!/usr/bin/env sh
set -eu

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
launcher=$(cygpath -am -- "$repo_root/scripts/actrium/run-windows.ps1")
if ! powershell=$(command -v pwsh.exe || command -v powershell.exe); then
    system_root=${SystemRoot:-${SYSTEMROOT:-C:/Windows}}
    powershell=$(cygpath -au -- "$system_root/System32/WindowsPowerShell/v1.0/powershell.exe")
    [ -f "$powershell" ] || fail 'Windows PowerShell is required to launch Actrium.'
fi

if [ "${1:-}" = --portable-dir ]; then
    if [ "$#" -lt 2 ] || [ -z "$2" ] || [ "$2" = -- ]; then
        fail 'Pass the portable build directory after --portable-dir.'
    fi
    portable_dir=$(cygpath -am -- "$2")
    shift 2
    exec "$powershell" -NoProfile -ExecutionPolicy RemoteSigned -File "$launcher" -PortableDirectory "$portable_dir" "$@"
fi

exec "$powershell" -NoProfile -ExecutionPolicy RemoteSigned -File "$launcher" "$@"
