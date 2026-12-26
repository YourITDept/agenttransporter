# syntax=docker/dockerfile:1.6
#=====================================================================================\
# Project: AgentTransporter
#    Repo: agenttransporter
#    File: docker/Dockerfile
# Version: 1.0.0
# Changed: 2026-12-25 06:45:00 PM PST
#+++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++++|
# Notes:
#   The image youritdepartment/agenttransporter: Ubuntu, Homebrew, and AgentTransporter installed with it.
#   Build your own, with your changes, in this folder:
#     docker build -t my-agenttransporter .
#   Then set DOCKER_IMAGE="my-agenttransporter" and DOCKER_PULL_POLICY="never" in your Environment file.
#
#   Another base than Ubuntu works too, if it has glibc 2.34 or newer (so not Alpine) and what Homebrew needs:
#   https://docs.brew.sh/Homebrew-on-Linux#requirements. Change FROM and the package names. The rest can stay.
#
#   Claude Code and Codex are not in the image. The first start downloads the one that the agent needs from its
#   maker, and checks it against share/programs.txt. The root is read-only when it runs (docker-compose.yml), and what must
#   be writable is on volumes.
#   The container starts as root, and our program starts the agent as octobot, who cannot read the storage's keys.
#   So there is no USER line at the end, on purpose.
#-------------------------------------------------------------------------------------/
FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd

# octobot runs the agent. service installs tools with Homebrew. Neither has a password or sudo.
ARG BOT_UID=1502
ARG SERVICE_UID=1501
ARG DEBIAN_FRONTEND=noninteractive

# No telemetry and no self-update of Claude Code, which would end up in a container that forgets it.
ENV DISABLE_TELEMETRY=1 \
    DISABLE_ERROR_REPORTING=1 \
    DISABLE_AUTOUPDATER=1 \
    HOMEBREW_NO_ANALYTICS=1 \
    HOMEBREW_TEMP=/home/linuxbrew/.tmp

# Only small tools. Add yours here, or install them later with Homebrew.
RUN apt-get update && \
    apt-get upgrade -y && \
    apt-get install -y --no-install-recommends \
      ca-certificates tzdata \
      curl git openssh-client \
      procps less file jq unzip \
      python3 && \
    rm -rf /var/lib/apt/lists/*

# The two users, and the places for the volumes. service's home is in Homebrew's volume, the only place where it can write.
RUN groupadd -g ${SERVICE_UID} service && \
    useradd -u ${SERVICE_UID} -g ${SERVICE_UID} --create-home --home-dir /home/linuxbrew --shell /bin/bash service && \
    groupadd -g ${BOT_UID} octobot && \
    useradd -u ${BOT_UID} -g ${BOT_UID} --create-home --home-dir /home/octobot --shell /bin/bash octobot && \
    install -d -o octobot -g octobot -m 0755 /space && \
    install -d -m 0700 /var/lib/agenttransporter /var/lib/agenttransporter-logins /var/lib/agenttransporter-settings && \
    install -d -m 0755 /var/lib/agenttransporter-programs && \
    install -d -o service -g service -m 0755 /home/linuxbrew /home/linuxbrew/.linuxbrew /home/linuxbrew/.tmp && \
    printf '\nif [ "$(id -u)" = %s ]; then export HOME=/home/linuxbrew PATH=/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:$PATH; cd; fi\n' \
      ${SERVICE_UID} >>/etc/bash.bashrc

# Homebrew. Docker copies it to its volume when that is new. A newer image does not change a volume that is there: brew update does.
USER service
RUN set -eu; \
    export HOME=/home/linuxbrew NONINTERACTIVE=1; \
    curl -fsSL --retry 5 --retry-all-errors -o /tmp/brew-install.sh https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh; \
    /bin/bash /tmp/brew-install.sh; rm /tmp/brew-install.sh

# Our program, from the newest release. VERSION is only there so that Docker does not take an old one from its cache.
ARG VERSION=latest
RUN set -eu; \
    export HOME=/home/linuxbrew PATH=/home/linuxbrew/.linuxbrew/bin:$PATH; \
    echo "Asked for: ${VERSION}"; \
    brew tap YourITDept/agenttransporter https://github.com/YourITDept/agenttransporter; \
    brew install YourITDept/agenttransporter/agenttransporter; \
    rm -rf "$HOME/.cache"; chmod -R a+rX /home/linuxbrew
USER root

# What runs as root may not be changed by service. So root gets a copy of its own, and Homebrew keeps only the tools.
RUN set -eu; \
    from=$(readlink -f /home/linuxbrew/.linuxbrew/opt/agenttransporter); \
    install -m 0755 "$from/bin/agenttransporter" /usr/local/bin/agenttransporter; \
    cp -r "$from/share/agenttransporter" /usr/local/share/agenttransporter; \
    chown -R root:root /usr/local/share/agenttransporter; chmod -R a+rX /usr/local/share/agenttransporter; \
    rm /home/linuxbrew/.linuxbrew/bin/agenttransporter; \
    agenttransporter --version
COPY --chmod=0644 codex-config.toml /tmp/codex-config.toml
RUN install -D -m 0644 /tmp/codex-config.toml /etc/codex/config.toml && rm /tmp/codex-config.toml

ENV HOME=/home/octobot \
    TRANSPORTER_DIR=/space \
    TRANSPORTER_AGENT_UID=${BOT_UID} \
    TRANSPORTER_STATE_DIR=/var/lib/agenttransporter \
    TRANSPORTER_STATUS_DIR=/run/agenttransporter \
    TRANSPORTER_LOGIN_DIR=/var/lib/agenttransporter-logins \
    TRANSPORTER_SETTINGS_DIR=/var/lib/agenttransporter-settings \
    TRANSPORTER_PROGRAMS=/var/lib/agenttransporter-programs \
    TRANSPORTER_SHARE=/usr/local/share/agenttransporter \
    TRANSPORTER_AGENT_PATH=/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:/usr/local/bin:/usr/bin:/bin
LABEL org.opencontainers.image.title="agenttransporter" \
      org.opencontainers.image.source="https://github.com/YourITDept/agenttransporter" \
      org.opencontainers.image.version="${VERSION}"
ENTRYPOINT ["agenttransporter"]
