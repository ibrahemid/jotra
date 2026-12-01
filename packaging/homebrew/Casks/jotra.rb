cask "jotra" do
  version "1.1.0"
  sha256 "df92923e4e84d93f92158f5e114bf3586f666e4f601eb8f1375353c48861f169"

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
    "~/Library/Logs/jotra",
    "~/Library/Logs/writ",
    "~/Library/Preferences/com.writ.editor.plist",
    "~/Library/Saved Application State/com.writ.editor.savedState",
    "~/Library/WebKit/com.writ.editor",
  ]
end
