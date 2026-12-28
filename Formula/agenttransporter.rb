#=====================================================================================\
# Project: AgentTransporter
#    Repo: agenttransporter
#    File: Formula/agenttransporter.rb
# Version: 1.0.0
# Changed: 2026-12-25 06:45:00 PM PST
#+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
# Notes:
#   For Homebrew on Linux. It installs the finished program of a release, and compiles nothing.
#   The version and checksums change by themselves when a release is published.
#-------------------------------------------------------------------------------------/
class Agenttransporter < Formula
  desc "Runs an AI agent in a folder that is saved to S3 and restarts anywhere"
  homepage "https://github.com/YourITDept/agenttransporter"
  version "013"
  license "Apache-2.0"

  depends_on :linux

  on_intel do
    url "https://github.com/YourITDept/agenttransporter/releases/download/v#{version}/agenttransporter-linux-amd64.tar.gz"
    sha256 "7892dc3d8813c0c9e10125fdcceb1a2027d230e68e8f6c06c0b07b62ce014116" # amd64
  end
  on_arm do
    url "https://github.com/YourITDept/agenttransporter/releases/download/v#{version}/agenttransporter-linux-arm64.tar.gz"
    sha256 "220b0b2569e7f4610c657c2b59236dfb7e51f54b9c72082ad27ea57b632711cf" # arm64
  end

  def install
    bin.install "bin/agenttransporter"
    pkgshare.install Dir["share/agenttransporter/*"]
  end

  test do
    assert_match "agenttransporter", shell_output("#{bin}/agenttransporter --version")
  end
end
