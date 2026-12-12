# Homebrew cask. The release workflow sets version and sha256 for each release.
#   brew tap kurtbuilds/agentbar https://github.com/kurtbuilds/agentbar
#   brew install --cask agentbar
cask "agentbar" do
  version "0.3.0"
  sha256 "435ea481d1262c371e07a48ce8993e336efb8ec41e349721e03bd9a28c40d1d1"

  url "https://github.com/kurtbuilds/agentbar/releases/download/v#{version}/AgentBar-#{version}.zip"
  name "AgentBar"
  desc "Menu bar app for coding agents' token usage and cost"
  homepage "https://github.com/kurtbuilds/agentbar"

  livecheck do
    url :url
    strategy :github_latest
  end

  # The app updates itself (Sparkle), so `brew upgrade` leaves it alone.
  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :tahoe"

  app "AgentBar.app"
  # The CLI ships inside the app, so app updates update it too.
  binary "#{appdir}/AgentBar.app/Contents/Helpers/agentbar"

  uninstall quit: "com.kurtbuilds.AgentBar"

  zap trash: [
    "~/Library/Application Support/AgentBar",
    "~/Library/Caches/AgentBar",
    "~/Library/Caches/com.kurtbuilds.AgentBar",
    "~/Library/HTTPStorages/com.kurtbuilds.AgentBar",
    "~/Library/Preferences/com.kurtbuilds.AgentBar.plist",
  ]
end
