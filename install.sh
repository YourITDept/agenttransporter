#!/bin/sh
#=====================================================================================\
# Project: AgentTransporter
#    Repo: agenttransporter
#    File: install.sh
# Version: 1.0.0
# Changed: 2026-12-25 06:45:00 PM PST
#+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
# Notes:
#   Installs AgentTransporter on this Linux computer, for you only: no root and no Docker.
#   Usage:
#     curl -fsSL https://github.com/YourITDept/agenttransporter/releases/latest/download/install.sh | sh
#   Or, with this file:
#     ./install.sh                 the newest release, in ~/.local
#     ./install.sh --version v011  this release
#     ./install.sh --to FOLDER     into FOLDER/bin and FOLDER/share
#   Run it again for a newer version. Agents that run keep the old one until their next start.
#-------------------------------------------------------------------------------------/
set -eu

# All of it is in functions, so that a download that was cut off does nothing.
stop() { echo "Error: $1" >&2; exit 1; }

usage() {
  cat <<'EOF'
Installs AgentTransporter for you only, without root and without Docker.
  install.sh                 the newest release, in ~/.local
  install.sh --version v011  this release
  install.sh --to FOLDER     into FOLDER/bin and FOLDER/share
EOF
}

main() {
  from=https://github.com/YourITDept/agenttransporter/releases/latest/download
  to=${HOME:?}/.local
  while [ $# -gt 0 ]; do
    case $1 in
      --version) from=https://github.com/YourITDept/agenttransporter/releases/download/${2:?--version needs a version}; shift ;;
      --to) to=${2:?--to needs a folder}; shift ;;
      --from) from=${2:?--from needs an address}; shift ;; # another place with the same files, to try a release
      -h|--help) usage; exit 0 ;;
      *) usage >&2; stop "\"$1\" is not an option. Nothing was changed." ;;
    esac
    shift
  done
  case $to in /*) ;; *) to=$PWD/$to ;; esac

  [ "$(uname -s)" = Linux ] || stop "this is for Linux. On a Mac or Windows, use the Docker image. Nothing was changed."
  [ "$(id -u)" != 0 ] || stop "run this as an ordinary user, not as root. Nothing was changed."
  case $(uname -m) in
    x86_64) arch=amd64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) stop "this computer's processor ($(uname -m)) is not supported, only x86_64 and aarch64." ;;
  esac
  glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | awk '{ print $2 }') || true
  [ -n "$glibc" ] || stop "this Linux has no glibc, such as Alpine. Use the Docker image. Nothing was changed."
  [ "$(printf '%s\n2.34\n' "$glibc" | sort -V | head -n 1)" = 2.34 ] ||
    stop "this Linux is too old: it has glibc $glibc, and 2.34 is needed, as in Ubuntu 22.04 or Debian 12. Use the Docker image. Nothing was changed."
  for tool in curl tar sha256sum; do
    command -v $tool >/dev/null || stop "$tool is needed. Install it first, for example with: sudo apt install $tool"
  done

  file=agenttransporter-linux-$arch.tar.gz
  mkdir -p "$to/bin" "$to/share"
  # In the same folder tree, so that the last step is only a change of names.
  new=$(mktemp -d "$to/share/.agenttransporter-XXXXXX")
  trap 'rm -rf "$new"' EXIT
  trap 'exit 1' INT TERM
  echo "Downloading $file"
  curl -fsSL --retry 3 -o "$new/$file" "$from/$file" || stop "the download failed. Nothing was changed."
  curl -fsSL --retry 3 -o "$new/SHA256SUMS" "$from/SHA256SUMS" || stop "the download of the checksums failed. Nothing was changed."
  grep "  $file\$" "$new/SHA256SUMS" >"$new/sum" || stop "the checksums do not name $file. Nothing was changed."
  (cd "$new" && sha256sum -c sum >/dev/null) || stop "the download is damaged: its checksum is wrong. Nothing was changed."
  mkdir "$new/files"
  tar xzf "$new/$file" -C "$new/files" --no-same-owner
  version=$("$new/files/bin/agenttransporter" --version) || stop "the program does not run on this computer. Nothing was changed."

  [ ! -e "$to/share/agenttransporter" ] || mv "$to/share/agenttransporter" "$new/old"
  mv "$new/files/share/agenttransporter" "$to/share/agenttransporter"
  mv -f "$new/files/bin/agenttransporter" "$to/bin/agenttransporter"
  echo "Installed: $version, in $to/bin"

  start=agenttransporter
  case ":$PATH:" in
    *":$to/bin:"*) ;;
    *)
      start=$to/bin/agenttransporter
      echo "$to/bin is not on your PATH. Many systems add it at your next login. To add it yourself:"
      echo "  echo 'export PATH=\"$to/bin:\$PATH\"' >> ~/.profile" ;;
  esac
  echo
  echo "Start your first agent, with a name of your choice:"
  echo "  $start my-agent"
}

main "$@"
