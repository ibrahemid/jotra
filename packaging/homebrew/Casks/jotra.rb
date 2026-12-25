cask "jotra" do
  version "1.2.0"
  sha256 "4eb1a92470477a6f0806c0733643bb951d5aaed1537ae9ecd7bcc94e6a756b24"

  url "https://github.com/ibrahemid/jotra/releases/download/v#{version}/Jotra_#{version}_universal.pkg"

  name "Jotra"
  desc "Light text editor for any text file, with full-text search and inline Markdown"
  homepage "https://github.com/ibrahemid/jotra"

  livecheck do
    url :url
    strategy :github_latest
  end

  auto_updates true
  depends_on macos: :monterey

  pkg "Jotra_#{version}_universal.pkg"

  uninstall pkgutil: "com.writ.editor",
            quit:    "com.writ.editor",
            delete:  [
              "/Applications/Jotra.app",
              "/Applications/Writ.app",
            ]

  zap trash: [
    "~/Library/Application Support/com.writ.editor",
    "~/Library/Application Support/jotra",
    "~/Library/Application Support/writ",
    "~/Library/Caches/com.writ.editor",
    "~/Library/Caches/jotra",
    "~/Library/Caches/writ",
    "~/Library/LaunchAgents/Jotra.plist",
    "~/Library/LaunchAgents/Writ.plist",
    "~/Library/Logs/jotra",
    "~/Library/Logs/writ",
    "~/Library/Preferences/com.writ.editor.plist",
    "~/Library/Saved Application State/com.writ.editor.savedState",
    "~/Library/WebKit/com.writ.editor",
  ]
end
