#!/bin/bash
set -euo pipefail

if [[ $(uname -s) != Darwin || $# != 1 ]]; then
    printf '%s\n' 'Usage on macOS: bash packaging/uninstall-macos.sh original-installer.pkg' >&2
    exit 2
fi
package=$(cd -- "$(dirname -- "$1")" && printf '%s/%s' "$PWD" "$(basename -- "$1")")
install_dir=/usr/local/libexec/anew
pkgutil --pkg-info io.anew.cli >/dev/null

work=$(mktemp -d "${TMPDIR:-/tmp}/anew-uninstall.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
pkgutil --expand-full "$package" "$work/pkg"
payload="$work/pkg/anew-cli.pkg/Payload"

# A receipt identifies the install, not the current contents of its files.
# Reject a partial or altered install before deleting anything.
shopt -s dotglob nullglob
entries=("$install_dir"/*)
if [[ -L "$install_dir" || ${#entries[@]} != 2 ]]; then
    printf '%s\n' 'Unexpected anew install directory contents; nothing removed.' >&2
    exit 1
fi
for name in anew LICENSE; do
    if [[ ! -f "$install_dir/$name" || -L "$install_dir/$name" || ! -f "$payload/$name" ]] ||
        ! cmp -s "$payload/$name" "$install_dir/$name"; then
        printf 'Installed %s does not match the original package; nothing removed.\n' "$name" >&2
        exit 1
    fi
done
sudo rm "$install_dir/anew" "$install_dir/LICENSE"
sudo rmdir "$install_dir"
sudo pkgutil --forget io.anew.cli
