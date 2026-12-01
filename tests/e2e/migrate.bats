#!/usr/bin/env bats
# mn migrate, mn room fix-direct: moving an account to another homeserver.
#
# Alice moves from @alice:localhost (profile "old") to @alice:localhost:8449
# on the second homeserver (profile "new"), both on device a. Bob stays on
# the first homeserver.

setup() {
    load helpers
    require_homeserver2
    # Migrating pages through histories and waits for federation.
    E2E_TIMEOUT=180

    alice_old=$(new_user alice)
    alice_new=$(new_user2 alice)
    bob=$(new_user bob)
    login_profile a old "$alice_old"
    login_profile2 a new "$alice_new"
    login b1 "$bob"
    # The new account needs a key backup for the copied keys; the old one
    # has one, too, so its keys come from there.
    new_recovery_key=$(mn_on a -p new recovery enable)
    mn_on a -p old recovery enable >/dev/null
}

# token_in PROFILE: the access token of alice's login in PROFILE.
token_in() {
    mn_on a -p "$1" --json homeserver --token --force | jq -r .token
}

# api2 TOKEN PATH [CURL ARGS...]: like `client_api`, on the second homeserver.
api2() {
    local token=$1 path=$2
    shift 2
    curl --silent --noproxy '*' --header "Authorization: Bearer $token" "$@" \
        "$E2E_HOMESERVER2/_matrix/client/v3$path"
}

# A DM between Bob and the old Alice: encrypted, in Alice's m.direct, with
# two messages from Bob.
dm_with_bob() {
    room=$(mn_on b1 room create --invite "$alice_old")
    mn_on a -p old room join "$room" >/dev/null
    client_api "$(token_in old)" "/user/$alice_old/account_data/m.direct" \
        -X PUT --data "{\"$bob\": [\"$room\"]}" >/dev/null
    # Alice's device must be known to Bob before he encrypts for it.
    mn_on a -p old whoami >/dev/null
    mn_on b1 send --room "$room" "before 1" >/dev/null
    mn_on b1 send --room "$room" "before 2" >/dev/null
}

# members ROOM: the joined members, as the server knows them (`mn room info`
# also lists those who left).
members() {
    client_api "$(token_of b1)" "/rooms/$1/joined_members" | jq -r '.joined | keys | sort | join(" ")'
}

@test "a DM moves to the new account with history and keys, the old one leaves" {
    dm_with_bob

    run --separate-stderr mn_on a migrate --from old --to new
    assert_success
    assert_output --partial "$room"
    assert_output --partial "done"

    # Only the new Alice is left: a two-person DM again.
    assert_equal "$(members "$room")" "$(printf '%s\n' "$alice_new" "$bob" | sort | paste -sd ' ')"

    # The new account reads the messages from before it joined.
    run --separate-stderr mn_on a -p new --json messages --room "$room" --limit 100
    assert_success
    assert_equal "$(contents | jq -r '[.[].body] | join(",")')" "before 1,before 2"

    # It has the room as DM with Bob.
    run api2 "$(token_in new)" "/user/$alice_new/account_data/m.direct"
    assert_equal "$(jq -r --arg bob "$bob" '.[$bob] | join(",")' <<<"$output")" "$room"
}

@test "another device of the new account reads the history via its key backup" {
    dm_with_bob
    mn_on a migrate --from old --to new >/dev/null

    mn_on c -p new login "$alice_new" --homeserver "$E2E_HOMESERVER2" --device-name c \
        <<<"$(password_of "$alice_new")" 2>/dev/null
    mn_on c -p new recovery recover <<<"$new_recovery_key"

    run --separate-stderr mn_on c -p new --json messages --room "$room" --limit 100
    assert_success
    assert_equal "$(contents | jq -r '[.[].body] | join(",")')" "before 1,before 2"
}

@test "history hidden from the new account keeps the old one in the room" {
    dm_with_bob
    client_api "$(token_of b1)" "/rooms/$room/state/m.room.history_visibility/" \
        -X PUT --data '{"history_visibility": "joined"}' >/dev/null

    run --separate-stderr mn_on a --json migrate --from old --to new
    assert_failure
    entry=$(jq -c --arg room "$room" '.[] | select(.room_id == $room)' <<<"$output")
    assert [ "$(jq -r .missing_events <<<"$entry")" -gt 0 ]
    assert_equal "$(jq -r .step <<<"$entry")" joined
    assert_equal "$(members "$room")" \
        "$(printf '%s\n' "$alice_new" "$alice_old" "$bob" | sort | paste -sd ' ')"

    # Unless explicitly accepted.
    run --separate-stderr mn_on a migrate --from old --to new --allow-incomplete
    assert_success
    assert_equal "$(members "$room")" "$(printf '%s\n' "$alice_new" "$bob" | sort | paste -sd ' ')"
}

@test "the report says what was done, in JSON with the counts" {
    dm_with_bob

    run --separate-stderr mn_on a --json migrate --from old --to new
    assert_success
    entry=$(jq -c --arg room "$room" '.[] | select(.room_id == $room)' <<<"$output")
    assert_equal "$(jq -r .step <<<"$entry")" done
    assert_equal "$(jq -r .direct <<<"$entry")" true
    assert_equal "$(jq -r .missing_events <<<"$entry")" 0
    assert_equal "$(jq -r .undecryptable <<<"$entry")" 0
    assert [ "$(jq -r .keys_copied <<<"$entry")" -ge 1 ]
}

@test "--dry-run changes nothing" {
    dm_with_bob

    run --separate-stderr mn_on a --json migrate --from old --to new --dry-run
    assert_success
    entry=$(jq -c --arg room "$room" '.[] | select(.room_id == $room)' <<<"$output")
    assert_equal "$(jq -r .step <<<"$entry")" pending
    assert_equal "$(jq -r '.notes | index("invite") != null' <<<"$entry")" true

    assert_equal "$(members "$room")" "$(printf '%s\n' "$alice_old" "$bob" | sort | paste -sd ' ')"
}

@test "the new account gets the old one's power level" {
    room=$(mn_on a -p old room create --invite "$bob")
    mn_on b1 room join "$room" >/dev/null

    run --separate-stderr mn_on a migrate --from old --to new
    assert_success

    run api2 "$(token_in new)" "/rooms/$room/state/m.room.power_levels/"
    level=$(jq -r --arg u "$alice_new" '.users[$u] // empty' <<<"$output")
    # Room version 12 makes the creator's level infinite; the new account
    # gets the highest one there is.
    assert [ "${level:-0}" -ge 100 ]
}

@test "--keep-old does everything but leave" {
    dm_with_bob

    run --separate-stderr mn_on a migrate --from old --to new --keep-old
    assert_success
    assert_equal "$(members "$room")" \
        "$(printf '%s\n' "$alice_new" "$alice_old" "$bob" | sort | paste -sd ' ')"

    # A second run without it finishes the job.
    run --separate-stderr mn_on a migrate --from old --to new
    assert_success
    assert_equal "$(members "$room")" "$(printf '%s\n' "$alice_new" "$bob" | sort | paste -sd ' ')"
}

@test "the same profile on both sides is refused" {
    run mn_on a migrate --from old --to old
    assert_failure
    assert_output --partial "same profile"
}

@test "without a key backup on the new account nothing happens" {
    alice_bare=$(new_user2 alice)
    login_profile2 a bare "$alice_bare"
    dm_with_bob

    run mn_on a migrate --from old --to bare
    assert_failure
    assert_output --partial "no active key backup"
    assert_equal "$(members "$room")" "$(printf '%s\n' "$alice_old" "$bob" | sort | paste -sd ' ')"
}

@test "fix-direct points a DM at the partner's new account" {
    dm_with_bob
    mn_on a migrate --from old --to new >/dev/null

    # Bob moves, too: his new account joins, his old one leaves.
    bob_new=$(new_user2 bob)
    login_profile2 b1 new "$bob_new"
    mn_on b1 -p new recovery enable >/dev/null
    mn_on b1 migrate --from default --to new >/dev/null

    run --separate-stderr mn_on a -p new --json room fix-direct
    assert_success
    assert_equal "$(jq -r '.[0].after | join(" ")' <<<"$output")" "$bob_new"

    run api2 "$(token_in new)" "/user/$alice_new/account_data/m.direct"
    assert_equal "$(jq -r 'keys | join(" ")' <<<"$output")" "$bob_new"

    # Nothing left to fix.
    run --separate-stderr mn_on a -p new --json room fix-direct
    assert_success
    assert_output "[]"
}
