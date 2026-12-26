#!/bin/sh
# Starts the extension. Uses the program built here with `cargo build --release`
# if there is one. Otherwise it downloads the released program once and checks it
# against release.txt, which is part of this repository.
set -eu
here=$(cd "$(dirname "$0")" && pwd)

if [ -x "$here/target/release/kd-whatsapp" ]; then
  exec "$here/target/release/kd-whatsapp" "$@"
fi

stop() { echo "$1" >&2; exit 1; }

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=macos-arm64 ;;
  Darwin-x86_64) target=macos-x64 ;;
  Linux-x86_64) target=linux-x64 ;;
  Linux-aarch64) target=linux-arm64 ;;
  *) stop "There is no ready-made program for this computer. Build it with: cargo build --release" ;;
esac

version=$(awk '$1 == "version" { print $2 }' "$here/release.txt")
sum=$(awk -v t="$target" '$1 == t { print $2 }' "$here/release.txt")
[ -n "$version" ] && [ -n "$sum" ] || stop "This version has no ready-made program for $target. Build it with: cargo build --release"

check() {
  if command -v shasum >/dev/null 2>&1; then found=$(shasum -a 256 "$1"); else found=$(sha256sum "$1"); fi
  [ "${found%% *}" = "$sum" ]
}

program="$here/bin/kd-whatsapp-$version-$target"
if ! [ -f "$program" ] || ! check "$program"; then
  mkdir -p "$here/bin"
  part="$program.$$"
  trap 'rm -f "$part"' EXIT
  curl --proto '=https' --tlsv1.2 -fsSL --retry 2 --max-time 100 -o "$part" \
    "https://github.com/KD-100/kd-whatsapp/releases/download/v$version/kd-whatsapp-$target" \
    || stop "The program couldn't be downloaded from GitHub. Is this computer online?"
  check "$part" || stop "The downloaded program isn't the one this version expects, so it wasn't started."
  chmod 700 "$part"
  mv "$part" "$program"
  trap - EXIT
fi
exec "$program" "$@"
