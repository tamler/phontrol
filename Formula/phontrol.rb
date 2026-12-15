class Phontrol < Formula
  desc "Unattended, context-efficient Android & iOS phone control CLI for AI agents"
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
