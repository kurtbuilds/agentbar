set shell := ["bash", "-euo", "pipefail", "-c"]

app_dir := "app"
derived := app_dir / "build"

# List recipes.
default:
    @just --list

# Build the Rust core into app/AgentBarCore.xcframework plus its Swift bindings.
core profile="release":
    scripts/build-xcframework.sh {{profile}}

# Generate the Xcode project from app/project.yml (after building the core it links).
gen: core
    cd {{app_dir}} && xcodegen generate --quiet

# Build the app (config: Debug or Release).
build config="Debug": gen
    xcodebuild -project {{app_dir}}/AgentBar.xcodeproj -scheme AgentBar \
        -configuration {{config}} -destination 'platform=macOS' \
        -derivedDataPath {{derived}} -quiet build

# Build and launch the app (Debug). Extra args go to the app, e.g. `just run -AgentBarMock firstrun`.
run *args: (build "Debug")
    -pkill -x AgentBar
    open -n {{derived}}/Build/Products/Debug/AgentBar.app --args -AgentBarOpenWindow YES {{args}}

# Build Release, install AgentBar.app into /Applications and the `agentbar` CLI into ~/.cargo/bin, then launch.
install: (build "Release")
    -pkill -x AgentBar
    rm -rf /Applications/AgentBar.app
    ditto {{derived}}/Build/Products/Release/AgentBar.app /Applications/AgentBar.app
    cargo install --quiet --locked --path crates/agentbar-cli
    open /Applications/AgentBar.app
    @echo "Installed /Applications/AgentBar.app and $(command -v agentbar)"

# End-to-end check that quitting pushes the archive (real Debug app, synthetic fixtures, scratch dirs only).
e2e-quit: (build "Debug")
    scripts/e2e-quit-push.sh

# Run the Rust and app test suites.
test: gen
    cargo test --workspace
    xcodebuild -project {{app_dir}}/AgentBar.xcodeproj -scheme AgentBar \
        -configuration Debug -destination 'platform=macOS' \
        -derivedDataPath {{derived}} -quiet test CODE_SIGNING_ALLOWED=NO

# Build a release-style AgentBar.app + zip into dist/ (ad-hoc, updates off; options: scripts/package-app.sh).
package *args:
    scripts/package-app.sh {{args}}

# Check silent in-app updates end to end on this Mac: an old build updates itself from a local feed.
test-update:
    scripts/test-update.sh

# Release X.Y.Z: tag main's tip vX.Y.Z and push the tag; CI builds and publishes it (docs/RELEASING.md).
release version:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ "{{version}}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "usage: just release X.Y.Z" >&2; exit 2; }
    git fetch --quiet origin main --tags
    git tag -a "v{{version}}" -m "AgentBar {{version}}" origin/main
    git push --quiet origin "v{{version}}"
    echo "Tagged $(git rev-parse --short origin/main) as v{{version}}: https://github.com/kurtbuilds/agentbar/actions/workflows/release.yml"
