#!/usr/bin/env bash
set -euo pipefail

asset=$1
app_version=$2
build_number=$3
signed=${4-false}
team_id=${5:-}
if [[ "$signed" != true && "$signed" != false ]]; then
  echo 'ERROR: Expected true or false for signed DMG verification.' >&2
  exit 1
fi
if [[ "$signed" == true ]]; then
  if [[ ! "$team_id" =~ ^[A-Z0-9]{10}$ ]]; then
    echo 'ERROR: Signed DMG verification requires the expected Developer ID Team ID.' >&2
    exit 1
  fi
  developer_id="anchor apple generic
    and certificate 1[field.1.2.840.113635.100.6.2.6] exists
    and certificate leaf[field.1.2.840.113635.100.6.1.13] exists
    and certificate leaf[subject.OU] = \"$team_id\""
  codesign --verify --strict -R "=$developer_id" "$asset"
  xcrun stapler validate "$asset"
fi

mount_dir=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/actrium-mount.XXXXXX")
mounted=false
cleanup() {
  if [[ "$mounted" == true ]]; then
    hdiutil detach "$mount_dir"
  fi
  rmdir "$mount_dir"
}
trap cleanup EXIT

for attempt in 1 2 3; do
  if output=$(LC_ALL=C hdiutil attach -readonly -nobrowse -mountpoint "$mount_dir" "$asset" 2>&1); then
    printf '%s\n' "$output"
    mounted=true
    break
  fi
  printf '%s\n' "$output" >&2
  if [[ "$attempt" == 3 ]] || ! grep -Eiq 'resource (temporarily unavailable|busy)|device (or resource )?busy' <<< "$output"; then
    exit 1
  fi
  sleep "$attempt"
done

app="$mount_dir/Actrium.app/Contents"
test "$(readlink "$mount_dir/Applications")" = /Applications
test "$(lipo -archs "$app/MacOS/Actrium")" = arm64
test "$(plutil -extract CFBundleShortVersionString raw "$app/Info.plist")" = "$app_version"
test "$(plutil -extract CFBundleVersion raw "$app/Info.plist")" = "$build_number"
test -n "$(find "$app" -name system.jsbundle -size +0 -print -quit)"
if [[ "$signed" == true ]]; then
  bundle="$mount_dir/Actrium.app"
  renderer="$app/Helpers/ActriumRenderer.app"
  profile_tool="$(dirname "${BASH_SOURCE[0]}")/../../macos/scripts/macos_distribution_profile.py"
  codesign --verify --deep --strict "$bundle"
  # Keep the existing Host code identifier so Keychain access survives updates.
  host_identifier='io.actrium.actro'
  codesign --verify --strict -R "=identifier \"$host_identifier\" and $developer_id" "$bundle"
  codesign --verify --strict -R "=$developer_id" "$renderer"
  /usr/bin/python3 "$profile_tool" "$bundle" "$team_id"
  /usr/bin/python3 "$profile_tool" "$renderer" "$team_id"
  xcrun stapler validate "$bundle"
fi

shasum -a 256 "$asset" > "$asset.sha256"
shasum -a 256 -c "$asset.sha256"
