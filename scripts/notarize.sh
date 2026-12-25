#!/bin/bash
# Notarizes a .dmg or .zip with the key from .github/actions/apple-signing, and
# prints Apple's log when it's refused. notarytool itself exits 0 on "Invalid".
set -euo pipefail

file=$1
auth=(--key "$APPLE_API_KEY_PATH" --key-id "$APPLE_API_KEY" --issuer "$APPLE_API_ISSUER")

result=$(xcrun notarytool submit "$file" "${auth[@]}" --wait --output-format json)
echo "$result"
if [ "$(jq -r .status <<< "$result")" != Accepted ]; then
  xcrun notarytool log "$(jq -r .id <<< "$result")" "${auth[@]}"
  exit 1
fi
