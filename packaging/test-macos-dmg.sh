#!/bin/bash
set -euo pipefail

if [[ $# != 2 && ( $# != 3 || $3 != --window ) ]]; then
    printf '%s\n' 'Usage: bash packaging/test-macos-dmg.sh image.dmg release-directory [--window]' >&2
    exit 2
fi
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/anew-dmg.XXXXXX")
mounted=false
# Clean up only the disposable mount and application copy owned by this check.
cleanup() {
    if "$mounted"; then
        hdiutil detach "$work/mount" >/dev/null || return
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
mkdir "$work/mount" "$work/Applications" "$work/config"
hdiutil attach "$1" -readonly -nobrowse -mountpoint "$work/mount" >/dev/null
mounted=true
[[ $(readlink "$work/mount/Applications") == /Applications ]]
app="$work/Applications/anew.app"
ditto "$work/mount/anew.app" "$app"
hdiutil detach "$work/mount" >/dev/null
mounted=false
bundle="$app/Contents"
[[ $(plutil -extract CFBundleExecutable raw "$bundle/Info.plist") == anew-settings ]]
[[ $(plutil -extract CFBundlePackageType raw "$bundle/Info.plist") == APPL ]]
version=$(plutil -extract CFBundleShortVersionString raw "$bundle/Info.plist")
minimum_macos=$(plutil -extract LSMinimumSystemVersion raw "$bundle/Info.plist")
[[ $minimum_macos == 12.3 ]]
for name in anew anew-settings; do
    cmp "$2/$name" "$bundle/MacOS/$name"
    minos=$(xcrun vtool -show-build "$bundle/MacOS/$name" | grep -E '^[[:space:]]*minos[[:space:]]' | tr -s '[:blank:]' ' ')
    [[ $minos == " minos $minimum_macos" ]]
done
cmp "$root/LICENSE" "$bundle/Resources/LICENSE"
[[ $("$bundle/MacOS/anew") == "anew $version" ]]
[[ $("$bundle/MacOS/anew-settings" --version) == "anew-settings $version" ]]
# Check that the packaged settings worker dispatches to the bundled CLI without touching real credentials.
worker_reply=$(printf '%s' '"Recover"' | XDG_CONFIG_HOME="$work/config" "$bundle/MacOS/anew-settings" --panel-worker)
[[ $worker_reply == '{"Ok":"Recovered"}' ]]
if [[ ${3:-} == --window ]]; then
    # An imported profile without local credentials exercises the config path without writing to Keychain.
    mkdir "$work/config/anew"
    printf '%s\n' '{"agents":[{"profile":{"agent":"claude","name":"anew smoke fixture","baseUrl":"https://example.invalid/v1","models":[{"id":"smoke-model","name":"Smoke Model"}],"selected":[{"id":"smoke-model"}]},"keyIds":[],"enabled":false,"needsRestart":false}]}' > "$work/config/anew/agents.json"
    XDG_CONFIG_HOME="$work/config" swift "$root/packaging/test-macos-window.swift" "$app"
fi
rm -r -- "$app"
[[ ! -e "$app" ]]
printf '%s\n' 'macOS disk image and drag-copy lifecycle verified.'
