#!/bin/bash
set -euo pipefail

if [[ $(uname -s) != Darwin ]]; then
    printf '%s\n' 'Build the macOS disk image on macOS (hdiutil and Xcode Command Line Tools required).' >&2
    exit 1
fi
if (( $# != 2 )); then
    printf '%s\n' 'Usage: bash packaging/macos.sh path-to-release-anew path-to-release-anew-settings' >&2
    exit 2
fi
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
# Resolve relative paths before using the binaries as commands.
binary=$(cd -- "$(dirname -- "$1")" && printf '%s/%s' "$PWD" "$(basename -- "$1")")
settings=$(cd -- "$(dirname -- "$2")" && printf '%s/%s' "$PWD" "$(basename -- "$2")")
binary_arch=$(lipo -archs "$binary")
case $binary_arch in
    arm64) arch=arm64 ;;
    x86_64) arch=x64 ;;
    *) printf '%s\n' 'Expected one macOS architecture: arm64 or x86_64.' >&2; exit 1 ;;
esac
if [[ $(lipo -archs "$settings") != "$binary_arch" ]]; then
    printf '%s\n' 'The CLI and settings app must use the same macOS architecture.' >&2
    exit 1
fi
# macOS 12.3 ships WebKit 15.4, which provides the panel's HTML dialog and randomUUID APIs.
minimum_macos=12.3
for executable in "$binary" "$settings"; do
    minos=$(xcrun vtool -show-build "$executable" | grep -E '^[[:space:]]*minos[[:space:]]' | tr -s '[:blank:]' ' ')
    if [[ $minos != " minos $minimum_macos" ]]; then
        printf 'Build both binaries with MACOSX_DEPLOYMENT_TARGET=%s: %s\n' "$minimum_macos" "$executable" >&2
        exit 1
    fi
done
version_line=$("$binary")
if [[ $version_line =~ ^anew\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    version=${BASH_REMATCH[1]}
else
    printf '%s\n' 'Expected anew and a three-part version from the release binary.' >&2
    exit 1
fi

if [[ $("$settings" --version) != "anew-settings $version" ]]; then
    printf '%s\n' 'The settings app version must match the CLI version.' >&2
    exit 1
fi

dist="$root/dist"
name="anew-$version-macos-$arch.dmg"
mkdir -p -- "$dist"
if [[ -e "$dist/$name" || -L "$dist/$name" ]]; then
    printf 'Output already exists: %s\n' "$dist/$name" >&2
    exit 1
fi
work=$(mktemp -d "$dist/.macos.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
image="$work/image"
contents="$image/anew.app/Contents"
mkdir -p -- "$contents/MacOS" "$contents/Resources"
install -m 755 "$settings" "$contents/MacOS/anew-settings"
install -m 755 "$binary" "$contents/MacOS/anew"
install -m 644 "$root/LICENSE" "$contents/Resources/LICENSE"
ln -s /Applications "$image/Applications"

cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleExecutable</key><string>anew-settings</string>
    <key>CFBundleIdentifier</key><string>io.anew.settings</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>anew</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>$minimum_macos</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSAppTransportSecurity</key>
    <dict><key>NSAllowsLocalNetworking</key><true/></dict>
</dict>
</plist>
EOF
plutil -lint "$contents/Info.plist" >/dev/null
hdiutil create -srcfolder "$image" -volname anew -format UDZO "$work/$name" >&2
# Keep previously built images of the same version intact.
ln -h "$work/$name" "$dist/$name"
printf '%s\n' "$dist/$name"
