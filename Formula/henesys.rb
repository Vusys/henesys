# Rendered by .github/workflows/release.yml into Formula/henesys.rb on the master branch.
class Henesys < Formula
  desc "Makes heavy commands on a shared machine wait their turn, and says what they are waiting behind."
  homepage "https://github.com/Vusys/henesys"
  version "1.0.0-rc.2"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/Vusys/henesys/releases/download/v1.0.0-rc.2/henesys-1.0.0-rc.2-aarch64-apple-darwin.tar.gz"
      sha256 "a99cea0431c7d39f72df2350024c94bdc65cb892fe276edebf1ca92032ebd6e3"
    end
    on_intel do
      url "https://github.com/Vusys/henesys/releases/download/v1.0.0-rc.2/henesys-1.0.0-rc.2-x86_64-apple-darwin.tar.gz"
      sha256 "be697a7d70ab8db7a58d6755aa950c5ac5040dcb7975c8028014b8a73ee3eb2d"
    end
  end

  def install
    bin.install "henesys"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/henesys --version")
  end
end
