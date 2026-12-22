#!/bin/sh
# Run from a consumer repository's root. The lock lists the release and exact asset paths.
set -eu
case "${1:-}" in ''|--check) ;; *) echo 'Usage: scripts/sync-brand.sh [--check]' >&2; exit 2;; esac
read -r version checksum < brand.lock
case "$version" in v[0-9]*) ;; *) echo 'Invalid brand release' >&2; exit 1;; esac
work=$(mktemp -d "${TMPDIR:-/tmp}/tm-brand.XXXXXX")
trap 'rm -rf "$work"' EXIT HUP INT TERM
archive="the-mechanics-css-$version.zip"
curl -fsSL --retry 3 "https://github.com/hipotures/the-mechanics/releases/download/$version/$archive" -o "$work/$archive"
(cd "$work" && printf '%s  %s\n' "$checksum" "$archive" | sha256sum -c --quiet -)
tail -n +2 brand.lock | while read -r app file destination; do
  [ -n "$destination" ] || continue
  unzip -p "$work/$archive" "the-mechanics/brand/$app/$file" > "$work/asset"
  if [ "${1:-}" = --check ]; then
    cmp "$work/asset" "$destination"
  else
    mkdir -p "$(dirname "$destination")"
    cp "$work/asset" "$destination"
  fi
done
