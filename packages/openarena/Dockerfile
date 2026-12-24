# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

# An OpenArena dedicated server for gspawn, as gspawn.toml beside it runs it.
# The agent sets the command, the user and the mounts. The image holds no password.
FROM debian:13-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends openarena-server \
    && rm -rf /var/lib/apt/lists/* \
    # The target of the agent's read-only config mount. The root file system is read-only
    # at run time, so the file must exist in the image.
    && touch /usr/lib/openarena-server/baseoa/gspawn.cfg
# Links the package on ghcr.io to the repository.
LABEL org.opencontainers.image.source="https://github.com/no42-org/gspawn"
USER 10001:10001
EXPOSE 27960/udp
