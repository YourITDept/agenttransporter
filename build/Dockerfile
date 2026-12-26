# syntax=docker/dockerfile:1.6
#=====================================================================================\
# Project: AgentTransporter
#    Repo: agenttransporter
#    File: build/Dockerfile
# Version: 1.0.0
# Changed: 2026-12-25 06:45:00 PM PST
#+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
# Notes:
#   Compiles our program and packs it with the files it needs, for the kind of computer that builds it.
#   From the folder above:
#     docker build -f build/Dockerfile --output out .
#   Then out/ has bin/ and share/, as in a release. It takes 10 to 30 minutes, and needs no Rust on your computer.
#-------------------------------------------------------------------------------------/

# Debian 12, so that the program runs on every Linux with glibc 2.34 or newer.
FROM rust:1.100.1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock zellij-client.patch ./
# The font for the browser: Zellij's own fonts and zellij-client.patch go into Zellij's web page.
RUN set -eu; \
    mkdir src; touch src/main.rs; \
    cargo fetch --locked; \
    cd /usr/local/cargo/registry/src/*/zellij-client-0.46.1; \
    mkdir assets/fonts; \
    cp ../zellij-terminal-0.46.1/assets/fonts/IosevkaTerm-*.ttf \
       ../zellij-terminal-0.46.1/assets/fonts/SymbolsNerdFontMono-Regular.ttf \
       ../zellij-terminal-0.46.1/assets/fonts/LICENSE.md \
       ../zellij-terminal-0.46.1/assets/fonts/LICENSE-SymbolsNerdFont.md assets/fonts/; \
    patch -p1 --fuzz=0 </src/zellij-client.patch; \
    cp -r assets/fonts /fonts
COPY VERSION ./
COPY src src
# zlib goes into the program, so that a computer needs nothing but glibc.
RUN TRANSPORTER_VERSION=$(cat VERSION) LIBZ_SYS_STATIC=1 cargo build --release --locked

FROM build AS pack
ARG TARGETARCH
# The file explorer in the Files tab. https://github.com/sxyazi/yazi/releases has the checksums.
# Its musl files need no libraries. The gnu ones need glibc 2.39, newer than Ubuntu 22.04 and Debian 12 have.
ARG YAZI_VERSION=26.5.6
ARG YAZI_SHA256_AMD64=1031a02560d053301537195a6661d227c15cb4ce5c30481050b31e2b88681bff
ARG YAZI_SHA256_ARM64=dff4a6774069bdde616c3cd145275b462a5887229cd9bf6341e78063da37e84f
COPY share /out/share/agenttransporter
COPY licenses LICENSE /out/share/agenttransporter/licenses/
RUN set -eu; \
    case ${TARGETARCH} in \
      amd64) cpu=x86_64; sum=${YAZI_SHA256_AMD64} ;; \
      arm64) cpu=aarch64; sum=${YAZI_SHA256_ARM64} ;; \
      *) echo "not for ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/y.zip "https://github.com/sxyazi/yazi/releases/download/v${YAZI_VERSION}/yazi-$cpu-unknown-linux-musl.zip"; \
    echo "$sum  /tmp/y.zip" | sha256sum -c -; \
    python3 -m zipfile -e /tmp/y.zip /tmp/yazi; \
    cd /out; share=share/agenttransporter; \
    install -D -m 0755 /src/target/release/agenttransporter bin/agenttransporter; \
    install -D -m 0755 /tmp/yazi/*/yazi $share/bin/yazi; \
    install -m 0644 /tmp/yazi/*/LICENSE $share/licenses/LICENSE-yazi.md; \
    install -m 0644 /fonts/LICENSE.md $share/licenses/LICENSE-iosevka.md; \
    install -m 0644 /fonts/LICENSE-SymbolsNerdFont.md $share/licenses/; \
    chmod -R a+rX .; bin/agenttransporter --version

FROM scratch
COPY --from=pack /out /
