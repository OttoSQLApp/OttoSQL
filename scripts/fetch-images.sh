#!/bin/sh
# Fetches Docker images, all at once, for scripts/database-test-env.sh and
# scripts/clickhouse-test-env.sh: only those not here yet, and trying again when Docker's site is
# slow or busy.
#
#   scripts/fetch-images.sh <image>…
set -eu

fetch() {
    for wait in 5 20 60 0; do
        docker image inspect "$1" >/dev/null 2>&1 && return
        docker pull --quiet "$1" >/dev/null && return
        sleep "$wait"
    done
    echo "$1 couldn't be fetched." >&2
    return 1
}

[ $# -gt 0 ] || { echo "usage: $0 <image>…" >&2; exit 2; }
going=""
for image in "$@"; do
    fetch "$image" &
    going="$going $!"
done
failed=0
for one in $going; do
    wait "$one" || failed=1
done
exit "$failed"
