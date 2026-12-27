#!/bin/bash
set -euo pipefail

if [[ $(uname -s) != Darwin ]]; then
    printf '%s\n' 'Build the macOS installer on macOS (pkgbuild and Xcode Command Line Tools required).' >&2
    exit 1
fi
if (( $# != 1 )); then
    printf '%s\n' 'Usage: bash packaging/macos.sh path-to-release-anew' >&2
    exit 2
fi
root=$(cd -- "$(dirname -- "$0")/.." && pwd)
binary=$1
# Resolve relative paths before using the binary as a command.
binary=$(cd -- "$(dirname -- "$binary")" && printf '%s/%s' "$PWD" "$(basename -- "$binary")")
case $(lipo -archs "$binary") in
    arm64) arch=arm64; host_arch=arm64 ;;
    x86_64) arch=x64; host_arch=x86_64 ;;
    *) printf '%s\n' 'Expected one macOS architecture: arm64 or x86_64.' >&2; exit 1 ;;
esac
version_line=$("$binary")
if [[ $version_line =~ ^anew\ ([0-9]+\.[0-9]+\.[0-9]+)$ ]]; then
    version=${BASH_REMATCH[1]}
else
    printf '%s\n' 'Expected anew and a three-part version from the release binary.' >&2
    exit 1
fi

dist="$root/dist"
name="anew-$version-macos-$arch.pkg"
mkdir -p -- "$dist"
if [[ -e "$dist/$name" || -L "$dist/$name" ]]; then
    printf 'Output already exists: %s\n' "$dist/$name" >&2
    exit 1
fi
work=$(mktemp -d "$dist/.macos.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
mkdir -p -- "$work/payload" "$work/scripts" "$work/packages"
install -m 755 "$binary" "$work/payload/anew"
install -m 644 "$root/LICENSE" "$work/payload/LICENSE"
install -m 755 "$root/packaging/macos-scripts/preinstall" "$work/scripts/preinstall"
pkgbuild --root "$work/payload" --scripts "$work/scripts" --identifier io.anew.cli --version "$version" \
    --install-location /usr/local/libexec/anew "$work/packages/anew-cli.pkg"

cat > "$work/distribution.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<installer-gui-script minSpecVersion="2">
  <title>anew</title>
  <options customize="never" hostArchitectures="$host_arch"/>
  <domains enable_localSystem="true" enable_currentUserHome="false" enable_anywhere="false"/>
  <choices-outline><line choice="anew"/></choices-outline>
  <choice id="anew" visible="false"><pkg-ref id="io.anew.cli"/></choice>
  <pkg-ref id="io.anew.cli" version="$version">anew-cli.pkg</pkg-ref>
</installer-gui-script>
EOF
productbuild --distribution "$work/distribution.xml" --package-path "$work/packages" "$work/$name"
# Publish without replacing a previous package with the same name.
ln -h "$work/$name" "$dist/$name"
printf '%s\n' "$dist/$name"
