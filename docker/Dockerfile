# syntax=docker/dockerfile:1.6
#=====================================================================================\
# Project: AgentTransporter
#    Repo: agenttransporter
#    File: docker/Dockerfile
# Version: 2.0.0
# Changed: 2026-12-28 09:20:46 AM PST
#+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
# Notes:
#   The image youritdepartment/agenttransporter: Debian, Homebrew for more tools, and AgentTransporter.
#   Build your own, with your changes, in this folder:
#     docker build -t my-agenttransporter .
#   Then set DOCKER_IMAGE="my-agenttransporter" and DOCKER_PULL_POLICY="never" in your Environment file.
#
#   Another base than Debian works too, if it has glibc 2.34 or newer (so not Alpine) and what Homebrew needs:
#   https://docs.brew.sh/Homebrew-on-Linux#requirements. Change FROM and the package names. The rest can stay.
#
#   Claude Code and Codex are not in the image. The first start downloads the one that the agent needs from its
#   maker, and checks it against share/programs.txt. The root is read-only when it runs (docker-compose.yml), and what must
#   be writable is on volumes.
#   Homebrew is in the image as one packed file. The first start unpacks it to /home, which is on a volume or on a disk of
#   yours, so nothing that the agent installs is in the container's own layers.
#   The container starts as root, and our program starts the agent as the user agent, who cannot read the storage's keys.
#   So there is no USER line at the end, on purpose.
#-------------------------------------------------------------------------------------/
FROM debian:trixie-20261123-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS base

# The user agent runs the agent, and Homebrew is the agent's own. No password, no sudo.
ARG BOT_UID=1502
ARG DEBIAN_FRONTEND=noninteractive

# No telemetry and no self-update of Claude Code, which would end up in a container that forgets it.
ENV DISABLE_TELEMETRY=1 \
    DISABLE_ERROR_REPORTING=1 \
    DISABLE_AUTOUPDATER=1 \
    HOMEBREW_NO_ANALYTICS=1 \
    HOMEBREW_NO_ENV_HINTS=1 \
    HOMEBREW_TEMP=/home/linuxbrew/.tmp

# Only what our program and Homebrew need. The agent's tools come from Homebrew, below.
RUN apt-get update && \
    apt-get upgrade -y && \
    apt-get install -y --no-install-recommends \
      ca-certificates tzdata \
      curl git procps file && \
    rm -rf /var/lib/apt/lists/*

# The user, and the places for the volumes.
RUN groupadd -g ${BOT_UID} agent && \
    useradd -u ${BOT_UID} -g ${BOT_UID} --create-home --home-dir /home/agent --shell /bin/bash agent && \
    install -d -o agent -g agent -m 0755 /space /home/linuxbrew && \
    install -d -m 0700 /var/lib/agenttransporter /var/lib/agenttransporter-logins /var/lib/agenttransporter-settings && \
    install -d -m 0755 /var/lib/agenttransporter-programs && \
    printf '\nif [ "$(id -u)" = %s ]; then export PATH=/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:$PATH; fi\n' \
      ${BOT_UID} >>/etc/bash.bashrc

# Homebrew, and the agent's first tools from it, packed in one file. Add yours here, or let the agent install them later.
# homebrew.txt has their names. A newer image does not change a Homebrew that is unpacked already: brew upgrade does.
FROM base AS homebrew
USER agent
RUN set -eu; \
    export HOME=/home/agent NONINTERACTIVE=1; \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/brew-install.sh https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh; \
    /bin/bash /tmp/brew-install.sh; \
    export PATH=/home/linuxbrew/.linuxbrew/bin:$PATH; \
    brew install jq less unzip openssh python3; \
    brew tab --installed-on-request "$(basename /home/linuxbrew/.linuxbrew/Cellar/python@*)"; \
    for tool in jq less unzip ssh python3; do test -x /home/linuxbrew/.linuxbrew/bin/$tool; done; \
    mkdir /tmp/tools; brew list --installed-on-request >/tmp/tools/homebrew.txt; cat /tmp/tools/homebrew.txt; \
    tar czf /tmp/tools/homebrew.tar.gz -C /home/linuxbrew .linuxbrew

FROM base
COPY --from=homebrew --chown=root:root --chmod=0644 /tmp/tools/ /usr/local/share/agenttransporter-tools/
RUN chmod 0755 /usr/local/share/agenttransporter-tools

# Our program, from a release, with the same installer as on a computer. It checks the checksums. Not with Homebrew: that asks for a C
# compiler, which the image does not have. An ordinary user downloads and tries it, and root owns what is kept.
ARG VERSION=latest
ARG RELEASES=https://github.com/YourITDept/agenttransporter/releases
USER agent
RUN set -eu; \
    from=${RELEASES}/download/${VERSION}; [ "${VERSION}" != latest ] || from=${RELEASES}/latest/download; \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/install.sh "$from/install.sh"; \
    sh /tmp/install.sh --from "$from" --to /tmp/new
USER root
RUN set -eu; \
    install -m 0755 /tmp/new/bin/agenttransporter /usr/local/bin/agenttransporter; \
    cp -r /tmp/new/share/agenttransporter /usr/local/share/agenttransporter; \
    chown -R root:root /usr/local/share/agenttransporter; chmod -R a+rX,go-w /usr/local/share/agenttransporter; \
    rm -rf /tmp/new /tmp/install.sh; \
    agenttransporter --version
# What Claude Code and Codex are told about where they run.
COPY --chmod=0644 where-you-are.md /etc/claude-code/CLAUDE.md
COPY --chmod=0644 codex-config.toml /tmp/codex-config.toml
RUN install -D -m 0644 /tmp/codex-config.toml /etc/codex/config.toml && rm /tmp/codex-config.toml && chmod 0755 /etc/claude-code

ENV HOME=/home/agent \
    TRANSPORTER_DIR=/space \
    TRANSPORTER_AGENT_UID=${BOT_UID} \
    TRANSPORTER_STATE_DIR=/var/lib/agenttransporter \
    TRANSPORTER_STATUS_DIR=/run/agenttransporter \
    TRANSPORTER_LOGIN_DIR=/var/lib/agenttransporter-logins \
    TRANSPORTER_SETTINGS_DIR=/var/lib/agenttransporter-settings \
    TRANSPORTER_PROGRAMS=/var/lib/agenttransporter-programs \
    TRANSPORTER_SHARE=/usr/local/share/agenttransporter \
    TRANSPORTER_TOOLS=/usr/local/share/agenttransporter-tools \
    TRANSPORTER_AGENT_PATH=/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:/usr/local/bin:/usr/bin:/bin
LABEL org.opencontainers.image.title="agenttransporter" \
      org.opencontainers.image.source="https://github.com/YourITDept/agenttransporter" \
      org.opencontainers.image.version="${VERSION}"
ENTRYPOINT ["agenttransporter"]
