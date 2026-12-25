class Zipstream < Formula
  desc "Download and extract big archives without storing the archive"
  homepage "https://github.com/NOCLUTCHNOOB/Zip-stream"
  version "0.3.12"
  license any_of: ["MIT", "Apache-2.0"]

  on_macos do
    depends_on arch: :arm64
    url "https://github.com/NOCLUTCHNOOB/Zip-stream/releases/download/v0.3.12/zipstream-v0.3.12-macos-arm64.tar.gz"
    sha256 "7c5d4bb5028e1ded48b9418e0e400dd404dd933c43d3a1a0560eaa6f8f9f273c"
  end

  on_linux do
    depends_on arch: :x86_64
    url "https://github.com/NOCLUTCHNOOB/Zip-stream/releases/download/v0.3.12/zipstream-v0.3.12-linux-x86_64.tar.gz"
    sha256 "cbc2ae2ec39ab2e771477ef08aeee93060e71629b379f9eb54f6f135f33d1401"
  end

  def install
    bin.install "zipstream"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/zipstream --version")
  end
end
