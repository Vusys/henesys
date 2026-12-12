# Rendered by .github/workflows/release.yml into Formula/henesys.rb on the master branch.
class Henesys < Formula
  desc "Makes heavy commands on a shared machine wait their turn, and says what they are waiting behind."
  homepage "https://github.com/Vusys/henesys"
  version "1.0.0-rc.3"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Vusys/henesys/releases/download/v1.0.0-rc.3/henesys-1.0.0-rc.3-aarch64-apple-darwin.tar.gz"
      sha256 "d4bc267cca71e7daf026b10c40f15976a6ed8a8c5631f59db085ff83c9dc63f5"
    end
    on_intel do
      url "https://github.com/Vusys/henesys/releases/download/v1.0.0-rc.3/henesys-1.0.0-rc.3-x86_64-apple-darwin.tar.gz"
      sha256 "a6bd2e41be463962ec8861b21c7b2c3b61c3be8749a8c91b12b0adfa8a21bbca"
    end
  end

  def install
    bin.install "henesys"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/henesys --version")
  end
end
