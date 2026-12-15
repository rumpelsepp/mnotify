#!/usr/bin/env bash
# Start, stop or inspect the throwaway Synapses of the e2e suite: the main
# one (server name `localhost`, clients on port 8008) and a second one it
# federates with (server name `localhost:8449`, clients on port 8009), for
# what involves two homeservers, such as `mn import` into a new account.
#
#   tests/e2e/synapse.sh up | down | logs [2]
#
# Uses podman; set PODMAN=docker to use Docker instead. Both run in the host
# network, so they reach each other via localhost.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
podman=${PODMAN:-podman}
name=${E2E_SYNAPSE_NAME:-mnotify-e2e-synapse}
image=localhost/mnotify-e2e-synapse

# start NAME SERVER_NAME CLIENT_PORT FEDERATION_PORT
start() {
    local name=$1 server_name=$2 port=$3 federation_port=$4
    "$podman" rm --force --ignore "$name" >/dev/null 2>&1 || true
    "$podman" run --detach --rm --name "$name" --network host \
        --env SYNAPSE_SERVER_NAME="$server_name" \
        --env E2E_CLIENT_PORT="$port" --env E2E_FEDERATION_PORT="$federation_port" \
        "$image" >/dev/null
}

# wait_for NAME CLIENT_PORT: wait until it answers, then create its admin.
wait_for() {
    local name=$1 port=$2
    local url="http://127.0.0.1:$port/_matrix/client/versions"
    for _ in $(seq 120); do
        if curl --silent --fail --noproxy '*' --output /dev/null "$url"; then
            # The admin the suite creates its users with (via synadm).
            "$podman" exec "$name" register_new_matrix_user \
                --config /data/homeserver.yaml --user admin --password admin \
                --admin "http://localhost:$port" >/dev/null
            echo "synapse is up on http://localhost:$port"
            return
        fi
        sleep 0.5
    done
    echo "synapse $name did not come up within 60 s" >&2
    "$podman" logs "$name" >&2 || true
    exit 1
}

up() {
    "$podman" build --quiet --tag "$image" "$here/synapse" >/dev/null
    start "$name" localhost 8008 8448
    start "$name-2" localhost:8449 8009 8449
    wait_for "$name" 8008
    wait_for "$name-2" 8009
}

case ${1:-} in
up) up ;;
down) "$podman" stop --ignore "$name" "$name-2" >/dev/null ;;
logs) "$podman" logs "$name${2:+-$2}" ;;
*)
    echo "usage: $0 up|down|logs [2]" >&2
    exit 2
    ;;
esac
