#!/usr/bin/env sh
set -eu

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

portable_dir=
if [ "${1:-}" = --portable-dir ]; then
    if [ "$#" -lt 2 ] || [ -z "$2" ] || [ "$2" = -- ]; then
        fail 'Pass the portable build directory after --portable-dir.'
    fi
    portable_dir=$(cygpath -au -- "$2")
    shift 2
fi
if [ "${1:-}" = -- ]; then
    shift
fi

if [ -n "$portable_dir" ]; then
    executable="$portable_dir/Actrium.exe"
    [ -f "$executable" ] || fail "Actrium.exe is missing from '$portable_dir'."
    exec "$executable" "$@"
fi

core_bindgen=${ACTRIUM_WINDOWS_CORE_BINDGEN:-}
runtime_bindgen=${ACTRIUM_WINDOWS_RUNTIME_BINDGEN:-}
if [ -n "$runtime_bindgen" ] && [ -z "$core_bindgen" ]; then
    fail 'Realm admission requires both Core and runtime binding generators.'
fi

cargo=$(command -v cargo.exe) || fail 'cargo.exe is required to build Actrium Windows from source.'
dotnet=$(command -v dotnet.exe) || fail 'dotnet.exe is required to build Actrium Windows from source.'

repo_root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
repo_windows=$(cygpath -am -- "$repo_root")
target_windows="$repo_windows/target"
cd -- "$repo_root"

if [ -n "$runtime_bindgen" ]; then
    "$cargo" build --locked --release --lib --target-dir "$target_windows" --package actrium-core --package libactr
else
    "$cargo" build --locked --release --lib --target-dir "$target_windows" --package actrium-core
fi
cp -- target/release/actrium_core.dll windows/native/actrium_core.dll

set -- -- "$@"
if [ -n "$core_bindgen" ]; then
    core_generator=$(cygpath -u -- "$core_bindgen")
    core_bindings="$target_windows/windows-bindgen/client-core"
    "$core_generator" --no-format --out-dir "$core_bindings" \
        --config "$repo_windows/windows/tests/ffi/core-bindings.toml" \
        "$repo_windows/crates/actrium-core/src/actrium_core.udl"
    set -- "-p:CoreBindingsFile=$core_bindings/actrium_core.cs" "$@"
fi

if [ -n "$runtime_bindgen" ]; then
    runtime_generator=$(cygpath -u -- "$runtime_bindgen")
    runtime_bindings="$target_windows/windows-bindgen/client-runtime"
    "$runtime_generator" --library --crate actr --no-format --out-dir "$runtime_bindings" \
        --config "$repo_windows/windows/tests/ffi/runtime-bindings.toml" "$target_windows/release/actr.dll"
    cp -- target/release/actr.dll windows/native/actr.dll
    set -- "-p:RuntimeBindingsFile=$runtime_bindings/actr.cs" "$@"
fi

exec "$dotnet" run --project "$repo_windows/windows/Actrium.Windows.csproj" --configuration Release "$@"
