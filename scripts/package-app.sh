#!/usr/bin/env bash
# Builds a distributable AgentBar.app: Release build, the `agentbar` CLI inside it
# (Contents/Helpers/agentbar), signed inside-out, zipped, and optionally notarized.
#
#   scripts/package-app.sh [options]
#     --version X.Y.Z   CFBundleShortVersionString (default: project.yml's)
#     --build N         CFBundleVersion; must grow with every release, since Sparkle
#                       compares it (default: commit count of HEAD)
#     --identity ID     codesign identity (default "-": ad-hoc, for local testing)
#     --updates         turn on Sparkle (AGENTBAR_UPDATES=YES); release builds only
#     --bundle-id ID    another bundle identifier (scripts/test-update.sh uses one, so its
#                       builds keep their own settings, apart from the real app's)
#     --out DIR         output folder (default: dist)
#     --notarize        notarize and staple; needs --identity and either
#                       NOTARY_PROFILE (a `notarytool store-credentials` profile) or
#                       NOTARY_KEY_PATH + NOTARY_KEY_ID + NOTARY_ISSUER_ID (App Store Connect API key)
#
# Writes <out>/AgentBar.app and <out>/AgentBar-<version>.zip. See docs/RELEASING.md.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

version=""
build="$(git rev-list --count HEAD)"
identity="-"
updates=NO
notarize=false
bundle_id=com.kurtbuilds.AgentBar
dist=dist
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) version="$2"; shift 2 ;;
    --build) build="$2"; shift 2 ;;
    --identity) identity="$2"; shift 2 ;;
    --updates) updates=YES; shift ;;
    --notarize) notarize=true; shift ;;
    --bundle-id) bundle_id="$2"; shift 2 ;;
    --out) dist="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
if [[ -z "$version" ]]; then
  version="$(sed -n 's/^ *MARKETING_VERSION: "\(.*\)"/\1/p' app/project.yml | head -1)"
fi
if $notarize && [[ "$identity" == "-" ]]; then
  echo "--notarize needs a Developer ID --identity" >&2; exit 2
fi

target=aarch64-apple-darwin
derived=app/build
app="$dist/AgentBar.app"
zip="$dist/AgentBar-$version.zip"

echo "==> Rust core and CLI"
scripts/build-xcframework.sh release
CFLAGS_aarch64_apple_darwin="-mmacosx-version-min=26.0" \
  cargo build -q --release --locked -p agentbar-cli --target "$target"
cli="${CARGO_TARGET_DIR:-target}/$target/release/agentbar"

echo "==> AgentBar.app $version ($build), updates $updates"
(cd app && xcodegen generate --quiet)
# Unsigned here; signed below, inside-out, once the CLI is in the bundle.
xcodebuild -project app/AgentBar.xcodeproj -scheme AgentBar -configuration Release \
  -destination 'platform=macOS' -derivedDataPath "$derived" -quiet build \
  CODE_SIGNING_ALLOWED=NO PRODUCT_BUNDLE_IDENTIFIER="$bundle_id" \
  MARKETING_VERSION="$version" CURRENT_PROJECT_VERSION="$build" AGENTBAR_UPDATES="$updates"

rm -rf "$dist"
mkdir -p "$dist"
ditto "$derived/Build/Products/Release/AgentBar.app" "$app"
mkdir -p "$app/Contents/Helpers"
cp "$cli" "$app/Contents/Helpers/agentbar"

echo "==> Signing as $identity"
sign=(codesign --force --sign "$identity")
# Hardened runtime (required for notarization) and a secure timestamp with a real identity
# only: under the hardened runtime an ad-hoc app can't load the ad-hoc Sparkle framework
# (library validation wants one Team ID, and ad-hoc signatures have none).
[[ "$identity" != "-" ]] && sign+=(--options runtime --timestamp)
# Sparkle's helpers first (Sparkle's documented order for a non-sandboxed app), then the
# framework, the CLI and the app itself.
sparkle="$app/Contents/Frameworks/Sparkle.framework"
"${sign[@]}" "$sparkle/Versions/B/XPCServices/Installer.xpc"
"${sign[@]}" --preserve-metadata=entitlements "$sparkle/Versions/B/XPCServices/Downloader.xpc"
"${sign[@]}" "$sparkle/Versions/B/Autoupdate"
"${sign[@]}" "$sparkle/Versions/B/Updater.app"
"${sign[@]}" "$sparkle"
"${sign[@]}" --identifier com.kurtbuilds.agentbar-cli "$app/Contents/Helpers/agentbar"
"${sign[@]}" "$app"
codesign --verify --deep --strict "$app"

ditto -c -k --keepParent "$app" "$zip"

if $notarize; then
  echo "==> Notarizing"
  if [[ -n "${NOTARY_PROFILE:-}" ]]; then
    auth=(--keychain-profile "$NOTARY_PROFILE")
  else
    auth=(--key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID")
  fi
  xcrun notarytool submit "$zip" "${auth[@]}" --wait --timeout 30m
  xcrun stapler staple "$app"
  # Zip again so the download carries the stapled ticket (it opens offline too).
  rm "$zip"
  ditto -c -k --keepParent "$app" "$zip"
  spctl --assess --type execute --verbose "$app"
fi

echo "Built $zip"
