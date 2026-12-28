# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT

# A Quake III Arena dedicated server for gspawn, as gspawn.toml beside it runs it.
# Needs the build context `baseq3`: the directory with the owner's game files.
# They are commercial, so an image built here must not be published.
# The agent sets the command, the user and the mounts. The image holds no password.
FROM debian:13-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
    && apt-get install -y --no-install-recommends ioquake3-server \
    && rm -rf /var/lib/apt/lists/* \
    # The target of the agent's read-only config mount. The root file system is read-only
    # at run time, so the file must exist in the image.
    && touch /usr/lib/ioquake3/baseq3/gspawn.cfg
# pak0.pk3 is named beside the pattern, because a build without it must fail.
COPY --from=baseq3 --chmod=0644 pak0.pk3 *.pk3 /usr/lib/ioquake3/baseq3/
USER 10001:10001
EXPOSE 27960/udp
