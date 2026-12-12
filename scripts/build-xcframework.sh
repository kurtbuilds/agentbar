#!/usr/bin/env bash
# Builds the Rust core for the app:
#   app/AgentBarCore.xcframework   static library + C header + module map (agentbarFFI)
#   app/Generated/AgentBarCore.swift  UniFFI Swift bindings, compiled into the app target
#   app/Helpers/agentbar           the `agentbar` CLI, copied into AgentBar.app/Contents/Helpers
#
# Usage: scripts/build-xcframework.sh [debug|release]   (default: release)
set -euo pipefail

profile="${1:-release}"
root="$(cd "$(dirname "$0")/.." && pwd)"
target=aarch64-apple-darwin
cd "$root"
target_dir="${CARGO_TARGET_DIR:-$root/target}"

case "$profile" in
  release) cargo_flags=(--release); out_dir="$target_dir/$target/release" ;;
  debug) cargo_flags=(); out_dir="$target_dir/$target/debug" ;;
  *) echo "usage: $0 [debug|release]" >&2; exit 2 ;;
esac

# Compile the C dependencies (SQLite, zstd) for the app's deployment target. Not via
# MACOSX_DEPLOYMENT_TARGET: that also reaches host proc-macro dylibs.
export CFLAGS_aarch64_apple_darwin="-mmacosx-version-min=26.0"
rustup target add "$target" >/dev/null 2>&1 || true
cargo build -p agentbar-ffi --lib --target "$target" ${cargo_flags[@]+"${cargo_flags[@]}"}
cargo build -p agentbar-cli --target "$target" ${cargo_flags[@]+"${cargo_flags[@]}"}
lib="$out_dir/libagentbar_ffi.a"

gen="$(mktemp -d)"
trap 'rm -rf "$gen"' EXIT
cargo run -q -p agentbar-ffi --features bindgen --bin uniffi-bindgen-swift -- \
  "$lib" "$gen" --swift-sources --headers --modulemap \
  --module-name agentbarFFI --modulemap-filename module.modulemap

mkdir -p "$gen/headers"
mv "$gen"/*.h "$gen/module.modulemap" "$gen/headers/"

xcf="app/AgentBarCore.xcframework"
rm -rf "$xcf"
xcodebuild -create-xcframework -library "$lib" -headers "$gen/headers" -output "$xcf" >/dev/null

mkdir -p app/Generated
cp "$gen/agentbar.swift" app/Generated/AgentBarCore.swift

# The CLI ships inside the app (Contents/Helpers/agentbar); the Xcode build copies and signs it.
mkdir -p app/Helpers
cp "$out_dir/agentbar" app/Helpers/agentbar
echo "Built $xcf, app/Generated/AgentBarCore.swift and app/Helpers/agentbar ($profile)"
