class Phontrol < Formula
  desc "Playwright for real phones — pure-Rust Android & iOS CLI for AI agents"
  homepage "https://github.com/tamler/phontrol"
  head "https://github.com/tamler/phontrol.git", branch: "main"
  license "Apache-2.0"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
  end

  test do
    assert_match "phontrol", shell_output("#{bin}/phontrol --version")
  end
end
