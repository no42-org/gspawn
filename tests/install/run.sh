#!/bin/sh
# Copyright 2026 Ronny Trommer <ronny@no42.org>
# SPDX-License-Identifier: MIT
#
# Installs gspawn on this machine with install.sh, enrolls it with the dev broker,
# and removes it again with gspawn down.
#
#   sh tests/install/run.sh <release-dir>
#
# The release directory holds the archive, the versioned install.sh and SHA256SUMS.
# Runs as the build user and uses sudo where a step needs root.
# Needs Linux with systemd and Docker. It changes the machine, so it is meant for CI.
# Stops at the first failed step and names it.

set -eu

release=$(cd "$1" && pwd)
repo=$(cd "$(dirname "$0")/../.." && pwd)
version=$(sed -n 's/^version="\(.*\)"$/\1/p' "$release/install.sh")
gspawn=/usr/local/bin/gspawn
unit=/etc/systemd/system/gspawn.service
tmp=$(mktemp -d)
broker_pid=
step=setup

# Prints the reason to stderr and stops the test.
fail() {
    echo "$*" >&2
    exit 1
}

# Names the failed step, then leaves the machine as it was before the test.
cleanup() {
    status=$?
    set +e
    [ "$status" -eq 0 ] || echo "install test failed in step $step" >&2
    [ -z "$broker_pid" ] || kill "$broker_pid"
    [ ! -x "$gspawn" ] || sudo "$gspawn" down --yes
    # Also when down failed, so no service runs on without its unit.
    [ ! -e "$unit" ] || sudo systemctl disable --now gspawn
    sudo rm -f "$gspawn" "$unit"
    sudo systemctl daemon-reload
    rm -rf "$tmp"
    exit "$status"
}
trap cleanup EXIT

# Runs the step function $1 and names it.
run_step() {
    step=$1
    echo "step: $step"
    "$step"
}

# Runs the release's install.sh as root, with the release files from the directory $1.
install_from() {
    sudo env GSPAWN_RELEASE_URL="file://$1" sh "$1/install.sh"
}

# Waits up to 30 seconds for gspawn status to exit with status 0.
wait_connected() {
    for _ in $(seq 30); do
        if sudo "$gspawn" status >/dev/null 2>&1; then
            return
        fi
        sleep 1
    done
    sudo "$gspawn" status || true
    fail "gspawn status did not exit with status 0 within 30 seconds"
}

no_root_refused() {
    if out=$(GSPAWN_RELEASE_URL="file://$release" sh "$release/install.sh" 2>&1); then
        fail "install.sh succeeded without root"
    fi
    case $out in
    *"gspawn install: run this as root"*) ;;
    *) fail "unexpected output: $out" ;;
    esac
    [ ! -e "$gspawn" ] || fail "$gspawn exists"
}

bad_checksum_refused() {
    copy="$tmp/changed"
    cp -R "$release" "$copy"
    for archive in "$copy"/*.tar.gz; do
        printf x >>"$archive"
    done
    if out=$(install_from "$copy" 2>&1); then
        fail "install.sh succeeded with a changed archive"
    fi
    case $out in
    *"does not match its checksum"*) ;;
    *) fail "unexpected output: $out" ;;
    esac
    [ ! -e "$gspawn" ] || fail "$gspawn exists"
}

# Without sudo, so it also shows that the version check comes before the root check.
unversioned_refused() {
    if out=$(sh "$repo/install.sh" 2>&1); then
        fail "install.sh from the repository succeeded"
    fi
    case $out in
    *"this copy of install.sh has no version, take it from a release"*) ;;
    *) fail "unexpected output: $out" ;;
    esac
}

installs() {
    install_from "$release"
    [ "$(stat -c %a "$gspawn")" = 755 ] || fail "$gspawn is not in place with mode 0755"
    [ "$(stat -c %a "$unit")" = 644 ] || fail "$unit is not in place with mode 0644"
    out=$("$gspawn" --version)
    [ "$out" = "gspawn $version" ] || fail "gspawn --version printed: $out"
    enabled=$(systemctl is-enabled gspawn || true)
    [ "$enabled" = disabled ] || fail "systemctl is-enabled gspawn printed: $enabled"
}

up_starts_service() {
    # At the end of input the broker stops reading its console and keeps serving.
    "$repo/target/release/gspawn-devbroker" --listen 127.0.0.1:8787 --token t0ken \
        </dev/null >"$tmp/broker.out" 2>"$tmp/broker.err" &
    broker_pid=$!
    for _ in $(seq 30); do
        grep -q "listening on" "$tmp/broker.err" && break
        sleep 1
    done
    grep -q "listening on" "$tmp/broker.err" || fail "the dev broker did not start: $(cat "$tmp/broker.err")"
    out=$(sudo "$gspawn" up --insecure --broker http://127.0.0.1:8787 --token t0ken --registry ghcr.io/no42-org)
    case $out in
    *"service started"*) ;;
    *) fail "unexpected output: $out" ;;
    esac
    wait_connected
}

reinstall_restarts() {
    out=$(install_from "$release")
    echo "$out"
    case $out in
    *"restarted the running gspawn service"*) ;;
    *) fail "install.sh did not report the restart" ;;
    esac
    wait_connected
}

down_cleans() {
    sudo "$gspawn" down --yes
    if systemctl is-active --quiet gspawn; then
        fail "the service is still active"
    fi
    if sudo test -e /etc/gspawn/agent.toml; then
        fail "/etc/gspawn/agent.toml still exists"
    fi
    code=0
    sudo "$gspawn" status || code=$?
    [ "$code" -eq 1 ] || fail "gspawn status exited with status $code, not 1"
}

run_step no_root_refused
run_step bad_checksum_refused
run_step unversioned_refused
run_step installs
run_step up_starts_service
run_step reinstall_restarts
run_step down_cleans
echo "install test passed"
