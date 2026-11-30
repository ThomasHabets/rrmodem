#!/usr/bin/env bash
set -euo pipefail
current="$(awk -F '"' '/^version = "/ { print $2; exit }' Cargo.toml)"
stable='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
if [[ ! $current =~ $stable ]]; then
    echo "Invalid current version: $current" >&2
    exit 1
fi
next_patch="${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.$((BASH_REMATCH[3] + 1))"
new="${MANUAL_VERSION:-${BUMP_NEW_VERSION:-$next_patch}}"
if [[ ! $new =~ $stable || $new == "$current" ||
      $(printf '%s\n' "$current" "$new" | sort -V | tail -n 1) != "$new" ]]; then
    echo "Expected a stable version greater than $current, got $new" >&2
    exit 1
fi
if git show-ref --verify --quiet "refs/tags/v$new"; then
    echo "Release tag v$new already exists" >&2
    exit 1
fi
echo "Bumping rrmodem from $current to $new"
sed -i "0,/^version = /s/^version = .*/version = \"$new\"/" Cargo.toml
