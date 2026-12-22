# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

# An ioquake3 dedicated server for gspawn, as games/quake3.toml runs it.
# The image holds the engine only. Quake 3's game data is licensed and never part of it:
# the agent fetches the .pk3 files a spawn names and mounts them read-only.
# The agent sets the command, the user and the mounts. The image holds no password.
FROM debian:13-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ioquake3-server \
    && rm -rf /var/lib/apt/lists/* \
    # The target of the agent's read-only config mount. The root file system is read-only
    # at run time, so the file must exist in the image.
    && mkdir -p /usr/lib/ioquake3/baseq3 \
    && touch /usr/lib/ioquake3/baseq3/gspawn.cfg
USER 10001:10001
EXPOSE 27960/udp
