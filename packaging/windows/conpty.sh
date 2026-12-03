#!/usr/bin/env bash
# Puts Microsoft's ConPTY (conpty.dll and the OpenConsole.exe it starts) for x64 or arm64 in a
# folder, from its NuGet package, pinned and checked, with its license notice. lig.exe uses them
# when they're beside it: Windows' own console host drops what programs write that it doesn't
# know, such as the kitty graphics protocol's images (#71).
#
#   packaging/windows/conpty.sh x64 dist/lig-1.4.6-x86_64-pc-windows-msvc
set -euo pipefail

VERSION=1.25.261109001
# NuGet's hash of the package (its packageHash: SHA-512, base64).
SHA512=wA6Fbai2mUlsF2J+pmtWEoRTHiAisIGobFxJ9u4r9XFEug9JnOn0zucPLIb/ez93Jm4JUXr8pj+XAswWZpzLXg==

arch=${1:-} dir=${2:-}
case $arch in
  x64 | arm64) ;;
  *) echo "usage: $0 x64|arm64 <folder>" >&2; exit 2 ;;
esac
[ -n "$dir" ] || { echo "usage: $0 x64|arm64 <folder>" >&2; exit 2; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
package="$work/conpty.nupkg"
curl -fsSL --retry 3 -o "$package" \
  "https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/$VERSION/microsoft.windows.console.conpty.$VERSION.nupkg"
got=$(openssl dgst -sha512 -binary "$package" | base64 | tr -d '\r\n')
if [ "$got" != "$SHA512" ]; then
  echo "conpty.sh: the package doesn't match its pinned hash" >&2
  exit 1
fi

mkdir -p "$dir"
files=("runtimes/win-$arch/native/conpty.dll" "build/native/runtimes/$arch/OpenConsole.exe")
if command -v unzip >/dev/null 2>&1; then
  unzip -q -j -o "$package" "${files[@]}" -d "$dir"
else
  7z e -y -bso0 -o"$dir" "$package" "${files[@]}"
fi
cp "$(dirname "$0")/THIRD-PARTY-NOTICES.txt" "$dir/"
echo "conpty.sh: ConPTY $VERSION ($arch) in $dir"
