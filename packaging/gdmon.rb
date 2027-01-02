# The Homebrew formula. Every release fills in VERSION and the SHA256 sums, and puts it in
# aslamanver/homebrew-tap as Formula/gdmon.rb (see .github/workflows/release.yml).
class Gdmon < Formula
  desc "Fast, lightweight Google Drive sync CLI with ignore rules and multiple accounts"
  homepage "https://github.com/aslamanver/gdmon"
  version "VERSION"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/aslamanver/gdmon/releases/download/v#{version}/gdmon-macos-arm64.tar.gz"
      sha256 "SHA256"
    end
    on_intel do
      url "https://github.com/aslamanver/gdmon/releases/download/v#{version}/gdmon-macos-x64.tar.gz"
      sha256 "SHA256"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/aslamanver/gdmon/releases/download/v#{version}/gdmon-linux-arm64"
      sha256 "SHA256"
    end
    on_intel do
      url "https://github.com/aslamanver/gdmon/releases/download/v#{version}/gdmon-linux-x64"
      sha256 "SHA256"
    end
  end

  def install
    if OS.mac?
      # Homebrew unpacks the archive and goes into the only folder in it, the app.
      (prefix/"GDMon.app").install "Contents"
      bin.install_symlink prefix/"GDMon.app/Contents/MacOS/gdmon"
    else
      bin.install Dir["gdmon-*"].first => "gdmon"
    end
  end

  def caveats
    <<~EOS
      To start, go to the folder you want to sync and run:
        gdmon --setup

      To uninstall, first remove your sign-ins and history, then the program:
        gdmon --uninstall
        brew uninstall gdmon
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/gdmon --version")
  end
end
