#!/usr/bin/env bash
# Builds a distributable AgentBar.app: Release build, the `agentbar` CLI inside it
# (Contents/Helpers/agentbar), signed inside-out, zipped, and optionally notarized.
#
#   scripts/package-app.sh [options]
#     --version X.Y.Z   CFBundleShortVersionString (default: project.yml's)
#     --build N         CFBundleVersion; must grow with every release, since Sparkle
#                       compares it (default: commit count of HEAD)
#     --identity ID     codesign identity (default "-": ad-hoc, for local testing)
#     --profile FILE    Developer ID provisioning profile (.provisionprofile) for iCloud sync:
#                       embedded as Contents/embedded.provisionprofile, and the app is signed
#                       with AgentBar.entitlements set for production. Needs --identity;
#                       required with --notarize. Without it the app has no iCloud entitlement
#                       and runs without sync.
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
profile=""
team=559LGFZ96Q
icloud_container=iCloud.com.kurtbuilds.AgentBar
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) version="$2"; shift 2 ;;
    --build) build="$2"; shift 2 ;;
    --identity) identity="$2"; shift 2 ;;
    --updates) updates=YES; shift ;;
    --notarize) notarize=true; shift ;;
    --bundle-id) bundle_id="$2"; shift 2 ;;
    --out) dist="$2"; shift 2 ;;
    --profile) profile="$2"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
if [[ -z "$version" ]]; then
  version="$(sed -n 's/^ *MARKETING_VERSION: "\(.*\)"/\1/p' app/project.yml | head -1)"
fi
if $notarize && [[ "$identity" == "-" ]]; then
  echo "--notarize needs a Developer ID --identity" >&2; exit 2
fi
if $notarize && [[ -z "$profile" ]]; then
  echo "--notarize needs --profile: without it the release has no iCloud sync" >&2; exit 2
fi
if [[ -n "$profile" && "$identity" == "-" ]]; then
  echo "--profile needs a Developer ID --identity" >&2; exit 2
fi

target=aarch64-apple-darwin
derived=app/build
app="$dist/AgentBar.app"
zip="$dist/AgentBar-$version.zip"
entitlements="$derived/release.entitlements"

# The profile must be a Developer ID one for this team and bundle ID that grants the iCloud
# container and production push; otherwise macOS refuses to launch the signed app.
if [[ -n "$profile" ]]; then
  mkdir -p "$derived"
  profile_plist="$derived/profile.plist"
  security cms -D -i "$profile" > "$profile_plist" 2>/dev/null \
    || { echo "can't read provisioning profile $profile" >&2; exit 1; }
  pb() { /usr/libexec/PlistBuddy -c "Print $1" "$profile_plist" 2>/dev/null; }
  fail() { echo "provisioning profile $profile: $1" >&2; exit 1; }
  [[ "$(pb :ProvisionsAllDevices)" == true ]] \
    || fail "not a Developer ID profile (it lists devices)"
  [[ "$(pb ":Entitlements:com.apple.application-identifier")" == "$team.$bundle_id" ]] \
    || fail "is for $(pb ":Entitlements:com.apple.application-identifier"), not $team.$bundle_id"
  pb ":Entitlements:com.apple.developer.icloud-container-identifiers" | grep -qx " *$icloud_container" \
    || fail "doesn't grant the iCloud container $icloud_container"
  [[ "$(pb ":Entitlements:com.apple.developer.aps-environment")" == production ]] \
    || fail "doesn't grant production push notifications"
  if [[ "$(/bin/date -j -f '%a %b %d %T %Z %Y' "$(pb :ExpirationDate)" +%s 2>/dev/null || echo 0)" -lt "$(/bin/date +%s)" ]]; then
    fail "expired on $(pb :ExpirationDate)"
  fi

  # Development entitlements (what Xcode signs local builds with), switched to production,
  # plus the identifiers the profile is matched against.
  cp app/AgentBar/AgentBar.entitlements "$entitlements"
  pe() { /usr/libexec/PlistBuddy -c "$1" "$entitlements" >/dev/null; }
  pe "Set :com.apple.developer.aps-environment production"
  pe "Add :com.apple.developer.icloud-container-environment string Production"
  pe "Add :com.apple.application-identifier string $team.$bundle_id"
  pe "Add :com.apple.developer.team-identifier string $team"
fi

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
[[ -n "$profile" ]] && cp "$profile" "$app/Contents/embedded.provisionprofile"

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
if [[ -n "$profile" ]]; then
  "${sign[@]}" --entitlements "$entitlements" "$app"
else
  [[ "$identity" != "-" ]] && echo "warning: no --profile, so this build has no iCloud sync" >&2
  "${sign[@]}" "$app"
fi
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
