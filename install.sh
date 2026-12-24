#!/bin/sh
# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT
#
# Installs the gspawn agent and its systemd unit on a Linux box, or upgrades them.
#
#   curl -fsSL https://github.com/no42-org/gspawn/releases/latest/download/install.sh | sudo sh
#
# GSPAWN_RELEASE_URL names another place that holds the release files, such as a mirror on the LAN.
# The script is all functions and runs only from its last line,
# so a download cut short runs nothing.

set -eu

version="@VERSION@"

# Prints the reason to stderr and stops with status 1.
die() {
    echo "gspawn install: $*" >&2
    exit 1
}

# A release replaces the placeholder above. A copy from the repository still holds it.
# An empty version is refused too, since no release has one.
check_version() {
    case $version in
    "" | *@*) die "this copy of install.sh has no version, take it from a release" ;;
    esac
}

# Stops unless the box can run gspawn: root, Linux on x86_64 or aarch64, systemd, the tools
# this script needs, and a root Docker daemon. Sets arch and fetch.
check_box() {
    [ "$(id -u)" -eq 0 ] || die "run this as root, such as with sudo"
    [ "$(uname -s)" = Linux ] || die "gspawn runs on Linux only"
    arch=$(uname -m)
    case $arch in
    x86_64 | aarch64) ;;
    *) die "there is no gspawn build for $arch" ;;
    esac
    [ -d /run/systemd/system ] || die "systemd is not the running init"
    for tool in tar sha256sum awk docker; do
        command -v "$tool" >/dev/null 2>&1 || die "$tool is missing"
    done
    if command -v curl >/dev/null 2>&1; then
        fetch=curl
    elif command -v wget >/dev/null 2>&1; then
        fetch=wget
    else
        die "neither curl nor wget is there"
    fi
    docker info >/dev/null 2>&1 || die "docker info fails, the Docker daemon must run"
    case $(docker info --format '{{.SecurityOptions}}') in
    *rootless*) die "Docker runs rootless, gspawn needs the root daemon" ;;
    esac
    case $(docker info --format '{{.OperatingSystem}}') in
    *"Docker Desktop"*) die "Docker Desktop does not work, its host network belongs to a virtual machine" ;;
    esac
}

# Downloads the URL $1 to the file $2.
download() {
    if [ "$fetch" = curl ]; then
        curl -fsSL -o "$2" "$1" || die "cannot download $1"
    else
        wget -q -O "$2" "$1" || die "cannot download $1"
    fi
}

# Downloads the archive of this version and architecture into $tmp, checks it against
# SHA256SUMS and unpacks it into $tmp/files.
fetch_release() {
    base=${GSPAWN_RELEASE_URL:-https://github.com/no42-org/gspawn/releases/download/v$version}
    archive="gspawn-$version-$arch-unknown-linux-musl.tar.gz"
    download "$base/$archive" "$tmp/$archive"
    download "$base/SHA256SUMS" "$tmp/SHA256SUMS"
    # SHA256SUMS must be in text mode, "<hash>  <name>" per line.
    # In binary mode the name starts with "*", and no line matches.
    awk -v name="$archive" '$2 == name' "$tmp/SHA256SUMS" >"$tmp/archive.sha256"
    [ -s "$tmp/archive.sha256" ] || die "SHA256SUMS has no line for $archive"
    (cd "$tmp" && sha256sum -c archive.sha256 >/dev/null) || die "$archive does not match its checksum"
    mkdir "$tmp/files"
    tar -xzf "$tmp/$archive" -C "$tmp/files"
}

main() {
    check_version
    check_box
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    fetch_release
    install -m 0755 "$tmp/files/gspawn" /usr/local/bin/gspawn
    install -m 0644 "$tmp/files/gspawn.service" /etc/systemd/system/gspawn.service
    systemctl daemon-reload
    if systemctl is-active --quiet gspawn; then
        systemctl restart gspawn
        echo "restarted the running gspawn service"
    fi
    echo "installed gspawn $version, enroll the box with the token in GSPAWN_TOKEN:"
    echo "sudo --preserve-env=GSPAWN_TOKEN gspawn up --broker <broker-url> --registry <prefix>"
}

main "$@"
