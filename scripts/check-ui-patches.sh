#!/usr/bin/env bash
# Check that the jellyfin-web patches apply to the ui submodule, in order, as the
# Dockerfile applies them. Works on a temporary index: the ui working tree is not touched.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

index=$(mktemp)
trap 'rm -f "$index"' EXIT
export GIT_INDEX_FILE="$index"

git -C ui read-tree HEAD
for patch in patches/jellyfin-web/*.patch; do
    git -C ui apply --cached "../$patch"
    printf 'applies: %s\n' "$patch"
done
