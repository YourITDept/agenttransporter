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
  version "0"
  license "Apache-2.0"

  depends_on :linux

  on_intel do
    url "https://github.com/YourITDept/agenttransporter/releases/download/v#{version}/agenttransporter-linux-amd64.tar.gz"
    sha256 "0000000000000000000000000000000000000000000000000000000000000000" # amd64
  end
  on_arm do
    url "https://github.com/YourITDept/agenttransporter/releases/download/v#{version}/agenttransporter-linux-arm64.tar.gz"
    sha256 "0000000000000000000000000000000000000000000000000000000000000000" # arm64
  end

  def install
    bin.install "bin/agenttransporter"
    pkgshare.install Dir["share/agenttransporter/*"]
  end

  test do
    assert_match "agenttransporter", shell_output("#{bin}/agenttransporter --version")
  end
end
