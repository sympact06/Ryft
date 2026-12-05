cask "ryft" do
  version "@VERSION@"
  sha256 "@SHA256@"

  url "https://github.com/sympact06/Ryft/releases/download/v#{version}/Ryft-#{version}-macos-@ARCH@.zip"
  name "Ryft"
  desc "Native Git client"
  homepage "https://github.com/sympact06/Ryft"

  @ARCH_REQUIREMENT@
  auto_updates true

  app "Ryft.app"
  binary "#{appdir}/Ryft.app/Contents/MacOS/ryft"

  zap trash: [
    "~/Library/Application Support/dev.Ryft.Ryft",
    "~/Library/Saved Application State/dev.ryft.Ryft.savedState",
  ]
end
