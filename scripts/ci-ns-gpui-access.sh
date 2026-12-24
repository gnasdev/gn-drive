#!/usr/bin/env bash
# CI only: let cargo read the private ns-gpui repository with the deploy key in
# $KEY. The key stays in the runner's temp directory and is never printed.
set -euo pipefail
: "${KEY:?KEY is empty}"
: "${RUNNER_TEMP:?only for a CI runner}"

keyfile="$RUNNER_TEMP/ns-gpui-key"
(umask 077 && printf '%s\n' "$KEY" > "$keyfile")
# GitHub's published Ed25519 host key.
echo "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl" > "$RUNNER_TEMP/known_hosts"

git config --global url."ssh://git@github.com/ngosangns/ns-gpui".insteadOf https://github.com/ngosangns/ns-gpui
{
    echo "GIT_SSH_COMMAND=ssh -i $keyfile -o IdentitiesOnly=yes -o UserKnownHostsFile=$RUNNER_TEMP/known_hosts"
    echo "CARGO_NET_GIT_FETCH_WITH_CLI=true"
} >> "$GITHUB_ENV"
