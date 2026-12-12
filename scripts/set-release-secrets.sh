#!/usr/bin/env bash
# One-time (or key rotation): stores the release workflow's six secrets in GitHub without
# printing any of them. See docs/RELEASING.md.
#
#   scripts/set-release-secrets.sh <developer-id.cer> <developer-id.key> <AuthKey_XXXX.p8> <issuer-id>
#
# - Bundles the Developer ID certificate and its private key into a .p12 with a random
#   password, imports it into the login Keychain (for local signing) and stores both.
# - Stores the App Store Connect API key, its ID (from the file name) and the issuer ID.
# - Exports the Sparkle private key from the login Keychain and stores it.
set -euo pipefail

[[ $# -eq 4 ]] || { sed -n '5p' "$0" >&2; exit 2; }
cer="$1"; key="$2"; p8="$3"; issuer="$4"
repo=kurtbuilds/agentbar
root="$(cd "$(dirname "$0")/.." && pwd)"

work="$(mktemp -d)"
chmod 700 "$work"
trap 'rm -rf "$work"' EXIT

key_id="$(basename "$p8" .p8)"
key_id="${key_id#AuthKey_}"

echo "==> Developer ID certificate"
password="$(openssl rand -base64 24)"
/usr/bin/openssl x509 -inform DER -in "$cer" -out "$work/cert.pem"
# LibreSSL (/usr/bin/openssl) writes the PKCS#12 algorithms `security import` reads.
/usr/bin/openssl pkcs12 -export -inkey "$key" -in "$work/cert.pem" \
  -name "Developer ID Application" -passout "pass:$password" -out "$work/devid.p12"
security import "$work/devid.p12" -k "$HOME/Library/Keychains/login.keychain-db" \
  -P "$password" -T /usr/bin/codesign >/dev/null
base64 -i "$work/devid.p12" | gh secret set MACOS_CERTIFICATE_P12 --repo "$repo"
printf '%s' "$password" | gh secret set MACOS_CERTIFICATE_PASSWORD --repo "$repo"

echo "==> Notarization key ($key_id)"
gh secret set NOTARY_KEY_P8 --repo "$repo" < "$p8"
printf '%s' "$key_id" | gh secret set NOTARY_KEY_ID --repo "$repo"
printf '%s' "$issuer" | gh secret set NOTARY_ISSUER_ID --repo "$repo"

echo "==> Sparkle key"
generate_keys="$root/app/build/SourcePackages/artifacts/sparkle/Sparkle/bin/generate_keys"
[[ -x "$generate_keys" ]] || (cd "$root" && just build >/dev/null)
"$generate_keys" -x "$work/sparkle.key" >/dev/null
gh secret set SPARKLE_PRIVATE_KEY --repo "$repo" < "$work/sparkle.key"

echo "==> Stored:"
gh secret list --repo "$repo"
security find-identity -v -p codesigning | grep "Developer ID Application" || true
