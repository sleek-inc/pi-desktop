#!/bin/bash
# Sets up macOS signing for the release workflow. Run it once, on a Mac, as the
# Apple Developer team's Account Holder:
#
#   scripts/setup-macos-signing.sh
#
# It makes a private key and certificate request, waits while you create a
# Developer ID Application certificate and an App Store Connect API key on
# Apple's site, checks both, and stores them as GitHub Actions secrets with gh.
# Nothing secret is printed. The files stay in ~/.pi-desktop-signing: running
# this again picks up where it stopped. It never deletes anything from there,
# since Apple's files can be saved straight into it.
set -euo pipefail

repo=${PI_DESKTOP_REPO:-sleek-inc/pi-desktop}
dir=${PI_DESKTOP_SIGNING_DIR:-$HOME/.pi-desktop-signing}
# macOS's own openssl: `security import` can't read the .p12 that Homebrew's
# OpenSSL 3 writes by default.
openssl=/usr/bin/openssl

say() { printf '\n\033[1m%s\033[0m\n' "$*"; }
die() { printf '\n\033[31m%s\033[0m\n' "$*" >&2; exit 1; }
# Asks for a path. Dragging a file into Terminal escapes spaces with backslashes.
ask_file() {
  local path
  read -r -p "$1" path < /dev/tty
  path=$(printf '%s' "$path" | sed -e 's/\\\(.\)/\1/g' -e "s/^[ '\"]*//" -e "s/[ '\"]*$//")
  path=${path/#\~/$HOME}
  [ -f "$path" ] || die "No file at: $path"
  printf '%s' "$path"
}
# Copies a file into place, unless it's already the same file.
keep() { [ "$1" -ef "$2" ] || cp "$1" "$2"; }

[ "$(uname)" = Darwin ] || die "Run this on a Mac."
command -v gh > /dev/null || die "Install the GitHub CLI first: brew install gh && gh auth login"
[ "$(gh api "repos/$repo" --jq .permissions.admin)" = true ] ||
  die "gh needs admin access to $repo to set secrets. Check: gh auth status"

umask 077
mkdir -p "$dir"
cd "$dir"
work=$(mktemp -d)
keychain=$work/check.keychain-db
trap 'security delete-keychain "$keychain" 2> /dev/null || true; rm -rf "$work"' EXIT

if [ ! -f key.pem ]; then
  $openssl genrsa -out key.pem 2048 2> /dev/null
fi
if [ ! -f developer-id.cer ]; then
  $openssl req -new -key key.pem -subj "/CN=Pi Desktop release signing" -out request.certSigningRequest
  say "1. Create the certificate"
  cat <<TEXT
Apple's site and a Finder window with request.certSigningRequest are opening.
  - Choose "Developer ID Application" (under Software) and Continue.
  - If asked for a Sub-CA, choose G2.
  - Upload request.certSigningRequest, Continue, then Download.
TEXT
  open -R request.certSigningRequest
  open https://developer.apple.com/account/resources/certificates/add
  cer=$(ask_file "Drag the downloaded .cer file here and press Return: ")
  $openssl x509 -inform DER -in "$cer" -noout 2> /dev/null || die "That isn't a certificate."
  [[ $($openssl x509 -inform DER -in "$cer" -noout -subject) == *"Developer ID Application"* ]] ||
    die "That isn't a Developer ID Application certificate. Create one of that type and run this again."
  [ "$($openssl x509 -inform DER -in "$cer" -noout -pubkey)" = "$($openssl rsa -in key.pem -pubout 2> /dev/null)" ] ||
    die "That certificate was made from another request. Use $dir/request.certSigningRequest and run this again."
  keep "$cer" developer-id.cer
fi
$openssl x509 -inform DER -in developer-id.cer -out "$work/cert.pem"
$openssl x509 -in "$work/cert.pem" -noout -checkend 0 > /dev/null || die "The certificate has expired. Delete $dir and run this again."

if [ ! -f api-key-file ] || [ ! -f issuer ]; then
  say "2. Create the notarization key"
  cat <<TEXT
App Store Connect is opening at Users and Access > Integrations > Team Keys.
  - The first time, press Request Access.
  - Add a key named "Pi Desktop notarization" with the Developer role.
  - Download it. Apple lets you download it only once.
  - Copy the Issuer ID shown above the list of keys.
TEXT
  open https://appstoreconnect.apple.com/access/integrations/api
  p8=$(ask_file "Drag the downloaded AuthKey_….p8 file here and press Return: ")
  case $(basename "$p8") in
    AuthKey_*.p8) ;;
    *) die "Keep the file's original name, AuthKey_<key id>.p8: the key ID is read from it." ;;
  esac
  read -r -p "Paste the Issuer ID and press Return: " issuer < /dev/tty
  issuer=$(printf '%s' "$issuer" | tr -d '[:space:]')
  [[ $issuer =~ ^[0-9a-fA-F-]{36}$ ]] || die "An Issuer ID looks like 57246542-96fe-1a63-e053-0824d011072a."
  name=$(basename "$p8")
  keep "$p8" "$name"
  printf '%s' "$name" > api-key-file
  printf '%s' "$issuer" > issuer
fi
p8=$(cat api-key-file)
[ -f "$p8" ] || die "$dir/$p8 is missing. Put it back, or rm $dir/api-key-file and run this again."
key_id=${p8#AuthKey_}
key_id=${key_id%.p8}
key_id=${key_id%% *} # "AuthKey_ABC (1).p8", a second download

say "Checking them"
# The certificate's own issuer goes along, so the runner can build the chain.
issuer_hash=$($openssl x509 -in "$work/cert.pem" -noout -issuer_hash)
for ca in DeveloperIDG2CA DeveloperIDCA; do
  curl -fsSL "https://www.apple.com/certificateauthority/$ca.cer" -o "$work/ca.cer"
  if [ "$($openssl x509 -inform DER -in "$work/ca.cer" -noout -subject_hash)" = "$issuer_hash" ]; then
    $openssl x509 -inform DER -in "$work/ca.cer" -out "$work/issuer.pem"
  fi
done
[ -f "$work/issuer.pem" ] || die "The certificate wasn't issued by Apple's Developer ID authority."
password=$($openssl rand -hex 24)
$openssl pkcs12 -export -inkey key.pem -in "$work/cert.pem" -certfile "$work/issuer.pem" -out "$work/signing.p12" -passout "pass:$password"

# Sign something with it, from a temporary keychain like the workflow's.
security create-keychain -p check "$keychain"
security unlock-keychain -p check "$keychain"
security import "$work/signing.p12" -k "$keychain" -P "$password" -T /usr/bin/codesign > /dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k check "$keychain" > /dev/null
identity=$(security find-identity -p codesigning "$keychain" | sed -n 's/.*"\(Developer ID Application: .*\)".*/\1/p' | head -1)
[ -n "$identity" ] || die "macOS doesn't see a signing identity in the certificate."
echo "Certificate: $identity"

if xcrun --find notarytool > /dev/null 2>&1; then
  xcrun notarytool history --key "$p8" --key-id "$key_id" --issuer "$(cat issuer)" > /dev/null ||
    die "Apple refused the notarization key. If it mentions an agreement, accept it at https://developer.apple.com/account and run this again. Otherwise check the Issuer ID: rm $dir/issuer and run this again."
  echo "Notarization key: $key_id, accepted by Apple"
else
  echo "Notarization key: $key_id (not checked: notarytool needs Xcode; the workflow will check it)"
fi

say "Saving the secrets to $repo"
base64 < "$work/signing.p12" | tr -d '\n' | gh secret set APPLE_CERTIFICATE --repo "$repo"
printf '%s' "$password" | gh secret set APPLE_CERTIFICATE_PASSWORD --repo "$repo"
gh secret set APPLE_API_KEY_P8 --repo "$repo" < "$p8"
printf '%s' "$key_id" | gh secret set APPLE_API_KEY_ID --repo "$repo"
gh secret set APPLE_API_ISSUER --repo "$repo" < issuer

say "Done. macOS builds are signed and notarized from the next release run."
echo "Keep a private backup of $dir: Apple won't give you the key files again."
