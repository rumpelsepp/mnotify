# Runs once before all tests: log in the admins that create the test users
# and write a synadm config with each one's token.

# write_synadm_config HOMESERVER ADMIN PASSWORD STATE CONFIG
write_synadm_config() {
    local homeserver=$1 admin=$2 password=$3 state=$4 config=$5
    local mn=${MN:-$(cd "$BATS_TEST_DIRNAME/../.." && pwd)/target/release/mn}

    XDG_STATE_HOME=$state MN_NO_KEYRING=1 "$mn" login "$admin" \
        --homeserver "$homeserver" <<<"$password" 2>/dev/null
    local token
    token=$(XDG_STATE_HOME=$state MN_NO_KEYRING=1 "$mn" --json homeserver --token --force | jq -r .token)

    cat >"$config" <<EOT
user: "$admin"
token: "$token"
base_url: "$homeserver"
admin_path: /_synapse/admin
matrix_path: /_matrix
homeserver: ${admin#*:}
timeout: 30
ssl_verify: true
format: json
EOT
}

setup_suite() {
    export E2E_HOMESERVER=${E2E_HOMESERVER:-http://localhost:8008}
    export E2E_SYNADM=${E2E_SYNADM:-uvx synadm@0.49.2}
    export E2E_SYNADM_CONFIG=$BATS_SUITE_TMPDIR/synadm.yaml
    write_synadm_config "$E2E_HOMESERVER" "${E2E_ADMIN:-@admin:localhost}" \
        "${E2E_ADMIN_PASSWORD:-admin}" "$BATS_SUITE_TMPDIR/admin" "$E2E_SYNADM_CONFIG"

    # The second homeserver, federating with the first (see synapse.sh).
    # Tests that need it skip without it.
    export E2E_HOMESERVER2=${E2E_HOMESERVER2:-http://localhost:8009}
    export E2E_SYNADM2_CONFIG=$BATS_SUITE_TMPDIR/synadm2.yaml
    if curl --silent --fail --noproxy '*' --output /dev/null \
        "$E2E_HOMESERVER2/_matrix/client/versions"; then
        write_synadm_config "$E2E_HOMESERVER2" "${E2E_ADMIN2:-@admin:localhost:8449}" \
            "${E2E_ADMIN_PASSWORD:-admin}" "$BATS_SUITE_TMPDIR/admin2" "$E2E_SYNADM2_CONFIG"
    fi

    # Fetch synadm now, not in the first test.
    $E2E_SYNADM --version >/dev/null
}
