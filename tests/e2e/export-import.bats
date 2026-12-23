#!/usr/bin/env bats
# mn export, mn import: rooms into an encrypted archive and into new rooms.
#
# Alice (device a1) and Bob (b1) talk in an encrypted room; Alice exports it
# and imports it as her new account (device n1) on the same homeserver.

setup() {
    load helpers
    E2E_TIMEOUT=120
    alice_and_bob_in_room
    mn_on b1 send --room "$room" "one" >/dev/null
    first=$(mn_on b1 send --room "$room" "two")
    mn_on a1 send --room "$room" --reply-to "$first" "an answer" >/dev/null
    mn_on a1 send --room "$room" --emote "waves" >/dev/null
    printf 'log line\n' >"$BATS_TEST_TMPDIR/backup.log"
    mn_on a1 send --room "$room" --attachment "$BATS_TEST_TMPDIR/backup.log" >/dev/null

    archive=$BATS_TEST_TMPDIR/archive.tar.zst.age
    alice_new=$(new_user alice)
    login n1 "$alice_new"
}

# export ARGS...: export as Alice with the passphrase "secret".
export_archive() {
    mn_on a1 --json export "$archive" "$@" <<<"secret"
}

# import ARGS...: import as Alice's new account; the report is in $output.
import_archive() {
    run --separate-stderr mn_on n1 --json import "$archive" "$@" <<<"secret"
}

# The messages of the room ROOM as the new account, as in `mn messages`.
new_messages() {
    run --separate-stderr mn_on n1 --json messages --room "$1" --limit 100
    assert_success
}

@test "a room moves with sender, time, reply and file" {
    run --separate-stderr export_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].room_id' <<<"$output")" "$room"
    assert_equal "$(jq -r '.rooms[0].undecryptable' <<<"$output")" 0
    assert_equal "$(jq -r '.rooms[0].media' <<<"$output")" 1
    assert [ "$(jq -r .room_keys <<<"$output")" -ge 1 ]
    assert_equal "$(stat -c %a "$archive")" 600

    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 5
    assert [ "$(jq -r .room_keys <<<"$output")" -ge 1 ]
    new_room=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    refute [ "$new_room" = "$room" ]

    new_messages "$new_room"
    bodies=$(contents | jq -r '.[].body')
    assert_regex "$(sed -n 1p <<<"$bodies")" "^\[[0-9-]{10} [0-9:]{5}\] bob-[^:]*: one$"
    assert_regex "$(sed -n 2p <<<"$bodies")" "\] bob-[^:]*: two$"
    assert_regex "$(sed -n 3p <<<"$bodies")" "\] alice-[^:]*: an answer$"
    assert_regex "$(sed -n 4p <<<"$bodies")" "\] \* alice-[^ ]* waves$"
    assert_regex "$(sed -n 5p <<<"$bodies")" "\] alice-[^:]*$"

    # The reply points at the imported message.
    two=$(jq -r '[.[] | select(.type == "m.room.message")][1].event_id' <<<"$output")
    answer=$(contents | jq -c '.[2]')
    assert_equal "$(jq -r '."m.relates_to"."m.in_reply_to".event_id' <<<"$answer")" "$two"
    assert_equal "$(jq -r '."org.mnotify.import".room_id' <<<"$answer")" "$room"

    # The file was uploaded again, by the new account.
    file=$(contents | jq -c '.[4]')
    assert_equal "$(jq -r .msgtype <<<"$file")" m.file
    assert_equal "$(jq -r .filename <<<"$file")" backup.log
    assert_equal "$(jq -r .info.size <<<"$file")" 9
    run --separate-stderr mn_on a1 --json messages --room "$room" --limit 100
    assert_success
    old_url=$(contents | jq -r '.[4].file.url')
    refute [ "$(jq -r .file.url <<<"$file")" = "$old_url" ]
}

@test "the archive is age with the passphrase; a wrong one fails" {
    export_archive >/dev/null
    assert_equal "$(head -c 21 "$archive")" "age-encryption.org/v1"

    run mn_on n1 import "$archive" <<<"wrong"
    assert_failure
    assert_output --partial "wrong passphrase"
}

@test "without a file name, the archive is named after the account and time" {
    dir=$BATS_TEST_TMPDIR/out
    mkdir "$dir"
    run --separate-stderr mn_on a1 --json export "$dir" --no-media --no-keys <<<"secret"
    assert_success
    file=$(jq -r .file <<<"$output")
    assert_regex "$file" "^$dir/mn-export-alice-[^/]*_localhost-[0-9]{8}-[0-9]{6}\.tar\.zst\.age$"
    assert [ -f "$file" ]
}

@test "an existing archive is only replaced with --force" {
    export_archive >/dev/null

    run export_archive
    assert_failure
    assert_output --partial "--force"

    run export_archive --force
    assert_success
}

@test "an interrupted export goes on, and leaves nothing readable on the disk" {
    for name in first second; do
        other=$(mn_on a1 room create --name "$name")
        mn_on a1 send --room "$other" "plain text" >/dev/null
        mn_on a1 send --room "$other" --attachment "$BATS_TEST_TMPDIR/backup.log" >/dev/null
    done

    # Killed as soon as a room is done.
    export_archive >/dev/null 2>&1 &
    for _ in $(seq 1200); do
        [ -e "$archive.partial/00001.room.age" ] && break
        sleep 0.05
    done
    pkill -KILL -f "^$MN --json export $archive"
    wait $! || true
    assert [ ! -e "$archive" ]
    assert [ -e "$archive.partial/00001.room.age" ]
    run grep -rlE "plain text|log line|$alice" "$archive.partial"
    assert_failure
    for part in "$archive.partial"/*.age; do
        assert_equal "$(head -c 21 "$part")" "age-encryption.org/v1"
    done
    done_before=$(stat -c %i "$archive.partial/00001.room.age")

    run export_archive --limit 1
    assert_failure
    assert_output --partial "other options"
    assert_equal "$(stat -c %i "$archive.partial/00001.room.age")" "$done_before"

    run --separate-stderr export_archive
    assert_success
    assert_regex "$stderr" "Going on with the interrupted export"
    assert_equal "$(jq -r '.rooms | length' <<<"$output")" 3
    assert_equal "$(jq -r '[.rooms[].media] | add' <<<"$output")" 3
    assert [ ! -e "$archive.partial" ]

    import_archive --check
    assert_success
    assert_equal "$(jq -c '[.hashes, .rooms, .files]' <<<"$output")" "[true,3,3]"
    import_archive
    assert_success
    assert_equal "$(jq -r '[.rooms[].posted] | add' <<<"$output")" 9
}

@test "--check notices a damaged archive" {
    export_archive >/dev/null
    printf 'x' | dd of="$archive" bs=1 seek=2000 conv=notrunc 2>/dev/null
    run mn_on n1 import "$archive" --check <<<"secret"
    assert_failure
}

@test "--update adds what is new, and the import goes on from there" {
    run export_archive --update
    assert_failure
    assert_output --partial "does not exist"

    export_archive >/dev/null
    import_archive
    assert_success

    mn_on b1 send --room "$room" "six" >/dev/null
    printf 'more\n' >"$BATS_TEST_TMPDIR/more.log"
    mn_on a1 send --room "$room" --attachment "$BATS_TEST_TMPDIR/more.log" >/dev/null
    run --separate-stderr export_archive --update
    assert_success
    assert_equal "$(jq -r '.rooms[0].new_events' <<<"$output")" 2
    assert_equal "$(jq -r '.rooms[0].media' <<<"$output")" 1
    assert_equal "$(jq -r '.rooms[0].complete' <<<"$output")" true
    assert_equal "$(jq -r '.rooms[0].undecryptable' <<<"$output")" 0

    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].posted_before' <<<"$output")" 5
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 2
    new_messages "$(jq -r '.rooms[0].target_room_id' <<<"$output")"
    assert_regex "$(contents | jq -r '.[5].body')" "\] bob-[^:]*: six$"

    # Nothing new; a link to the archive stays one.
    ln -s "$archive" "$BATS_TEST_TMPDIR/link.age"
    run --separate-stderr mn_on a1 --json export "$BATS_TEST_TMPDIR/link.age" --update <<<"secret"
    assert_success
    assert_equal "$(jq -r '.rooms[0].new_events' <<<"$output")" 0
    assert [ -L "$BATS_TEST_TMPDIR/link.age" ]

    run mn_on a1 export "$archive" --update <<<"wrong"
    assert_failure
    assert_output --partial "wrong passphrase"
    run mn_on n1 export "$archive" --update <<<"secret"
    assert_failure
    assert_output --partial "the archive is from $alice"
}

@test "--update drops messages deleted since, with their files" {
    export_archive >/dev/null
    run --separate-stderr mn_on a1 --json messages --room "$room" --limit 100
    assert_success
    file=$(jq -r '[.[] | select(.type == "m.room.message")][4].event_id' <<<"$output")
    mn_on a1 redact --room "$room" --event-id "$file" >/dev/null
    mn_on b1 redact --room "$room" --event-id "$first" >/dev/null

    run --separate-stderr export_archive --update
    assert_success
    assert_equal "$(jq -r '.rooms[0].media' <<<"$output")" 0
    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 3
}

@test "--update completes a room cut by --limit" {
    export_archive --limit 2 >/dev/null
    run --separate-stderr export_archive --update
    assert_success
    assert_equal "$(jq -r '.rooms[0].complete' <<<"$output")" true
    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 5
}

@test "--update keeps rooms the account has left or that --room leaves out" {
    other=$(mn_on a1 room create --name other)
    mn_on a1 send --room "$other" "elsewhere" >/dev/null
    export_archive --no-media >/dev/null

    run --separate-stderr export_archive --update --room "$other"
    assert_success
    assert_equal "$(jq -r '.rooms | length' <<<"$output")" 1
    assert_equal "$(jq -r '.kept_rooms[0].room_id' <<<"$output")" "$room"

    client_api "$(token_of a1)" "/rooms/$(jq -rn --arg r "$room" '$r|@uri')/leave" \
        --request POST --data '{}' >/dev/null
    # This device may still take itself for a member.
    run --separate-stderr export_archive --update
    assert_success
    # A new one does not know the room.
    login a2 "$alice"
    run --separate-stderr mn_on a2 --json export "$archive" --update <<<"secret"
    assert_success
    assert_equal "$(jq -r '.kept_rooms[0].room_id' <<<"$output")" "$room"
    import_archive
    assert_success
    assert_equal "$(jq --arg r "$room" '.rooms[] | select(.room_id == $r) | .posted' <<<"$output")" 5
}

@test "--update takes an archived room along into the one that replaced it" {
    old=$room
    export_archive --no-media >/dev/null
    import_archive
    assert_success
    target=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    token=$(token_of a1)
    room=$(client_api "$token" "/rooms/$(jq -rn --arg r "$old" '$r|@uri')/upgrade" \
        --request POST --data '{"new_version": "10"}' | jq -r .replacement_room)
    # The archive has the old room even if the account does not any more.
    for action in leave forget; do
        client_api "$token" "/rooms/$(jq -rn --arg r "$old" '$r|@uri')/$action" \
            --request POST --data '{}' >/dev/null
    done

    login a2 "$alice"
    run --separate-stderr mn_on a2 --json export "$archive" --update --no-media <<<"secret"
    assert_success
    assert_equal "$(jq -r '.rooms | length' <<<"$output")" 1
    assert_equal "$(jq -r '.rooms[0].predecessors[0]' <<<"$output")" "$old"
    assert_equal "$(jq -r '.rooms[0].complete' <<<"$output")" true
    assert_equal "$(jq -r '.kept_rooms | length' <<<"$output")" 0

    # The import goes on in the same room; nothing is posted twice.
    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].room_id' <<<"$output")" "$room"
    assert_equal "$(jq -r '.rooms[0].target_room_id' <<<"$output")" "$target"
    assert_equal "$(jq -r '.rooms[0].posted_before' <<<"$output")" 5
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 0
}

@test "a second run posts nothing twice, --restart starts over" {
    export_archive >/dev/null
    import_archive
    new_room=$(jq -r '.rooms[0].target_room_id' <<<"$output")

    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].target_room_id' <<<"$output")" "$new_room"
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 0
    assert_equal "$(jq -r '.rooms[0].posted_before' <<<"$output")" 5
    new_messages "$new_room"
    assert_equal "$(contents | jq length)" 5

    import_archive --restart --limit 1
    assert_success
    refute [ "$(jq -r '.rooms[0].target_room_id' <<<"$output")" = "$new_room" ]
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 1

    # Restarted into the same room, the messages are really posted again.
    import_archive --restart --into "$new_room" --limit 1
    assert_success
    new_messages "$new_room"
    assert_equal "$(contents | jq length)" 6
}

@test "a room picked by name goes into the room of that name, after asking" {
    run --separate-stderr export_archive --no-media --no-keys
    assert_success
    name=$(jq -r '.rooms[0].name' <<<"$output")
    target=$(mn_on n1 room create --name "$name")

    # Not without a terminal to ask on.
    import_archive "$name"
    assert_failure
    assert_regex "$stderr" "pass --yes"

    mn_on n1 send --room "$target" "already here" >/dev/null
    import_archive "$name" --yes --limit 2
    assert_success
    assert_regex "$stderr" "the room is not empty"
    assert_equal "$(jq -r '.rooms[0].room_id' <<<"$output")" "$room"
    assert_equal "$(jq -r '.rooms[0].target_room_id' <<<"$output")" "$target"
    assert_regex "$stderr" "from the archive: .* \($room\)"
    assert_regex "$stderr" "into: .* \($target\)"
    new_messages "$target"
    assert_equal "$(contents | jq length)" 3

    import_archive "no such room" --yes
    assert_failure
    assert_regex "$stderr" "no room named"
}

@test "a group room takes its avatar along into the new room" {
    group=$(mn_on a1 room create --name group)
    token=$(token_of a1)
    python3 "$BATS_TEST_DIRNAME/make_png.py" 64 64 "$BATS_TEST_TMPDIR/avatar.png"
    avatar=$(curl --silent --header "Authorization: Bearer $token" \
        --header "Content-Type: image/png" --data-binary "@$BATS_TEST_TMPDIR/avatar.png" \
        "$E2E_HOMESERVER/_matrix/media/v3/upload" | jq -r .content_uri)
    client_api "$token" "/rooms/$(jq -rn --arg r "$group" '$r|@uri')/state/m.room.avatar" \
        --request PUT --data "{\"url\": \"$avatar\", \"info\": {\"mimetype\": \"image/png\"}}" \
        >/dev/null
    mn_on a1 send --room "$group" "hello group" >/dev/null

    export_archive --room "$group" --no-keys >/dev/null
    import_archive --no-keys
    assert_success
    new_group=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    state=$(client_api "$(token_of n1)" \
        "/rooms/$(jq -rn --arg r "$new_group" '$r|@uri')/state/m.room.avatar")
    assert_regex "$(jq -r .url <<<"$state")" "^mxc://"
    refute [ "$(jq -r .url <<<"$state")" = "$avatar" ]
    assert_equal "$(jq -r .info.mimetype <<<"$state")" image/png
}

@test "an upgraded room takes the history of the room it replaced along" {
    old=$room
    room=$(client_api "$(token_of a1)" "/rooms/$(jq -rn --arg r "$old" '$r|@uri')/upgrade" \
        --request POST --data '{"new_version": "10"}' | jq -r .replacement_room)
    assert_regex "$room" '^!'
    mn_on a1 send --room "$room" "after the upgrade" >/dev/null

    run --separate-stderr export_archive --no-media
    assert_success
    # The old room is not exported on its own, but as part of the new one.
    assert_equal "$(jq -r '.rooms | length' <<<"$output")" 1
    assert_equal "$(jq -r '.rooms[0].room_id' <<<"$output")" "$room"
    assert_equal "$(jq -r '.rooms[0].predecessors[0]' <<<"$output")" "$old"
    assert_equal "$(jq -r '.rooms[0].undecryptable' <<<"$output")" 0

    import_archive
    assert_success
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 6
    new_messages "$(jq -r '.rooms[0].target_room_id' <<<"$output")"
    bodies=$(contents | jq -r '.[].body')
    assert_regex "$(sed -n 1p <<<"$bodies")" "\] bob-[^:]*: one$"
    assert_regex "$(sed -n 6p <<<"$bodies")" "\] alice-[^:]*: after the upgrade$"
    # Each message names the room it really comes from.
    assert_equal "$(contents | jq -r '.[0]["org.mnotify.import"].room_id')" "$old"
    assert_equal "$(contents | jq -r '.[5]["org.mnotify.import"].room_id')" "$room"
}

@test "a replaced room the account cannot read is reported as missing" {
    old=$room
    token=$(token_of a1)
    room=$(client_api "$token" "/rooms/$(jq -rn --arg r "$old" '$r|@uri')/upgrade" \
        --request POST --data '{"new_version": "10"}' | jq -r .replacement_room)
    assert_regex "$room" '^!'
    # The new account only ever was in the new room.
    client_api "$token" "/rooms/$(jq -rn --arg r "$room" '$r|@uri')/invite" \
        --request POST --data "{\"user_id\": \"$alice_new\"}" >/dev/null
    mn_on n1 room join "$room" >/dev/null

    run --separate-stderr mn_on n1 --json export "$archive" --no-media --no-keys <<<"secret"
    assert_success
    assert_equal "$(jq -r '.rooms[0].room_id' <<<"$output")" "$room"
    assert_equal "$(jq -r '.rooms[0].complete' <<<"$output")" false
    assert_equal "$(jq -r '.rooms[0].missing_predecessors[0]' <<<"$output")" "$old"
}

@test "rooms that replaced the same room tell where its history is" {
    token=$(token_of a1)
    for name in left right; do
        client_api "$token" /createRoom --request POST --data "$(jq -nc --arg r "$room" --arg n "$name" \
            '{name: $n, creation_content: {predecessor: {room_id: $r, event_id: "$x"}}}')" >/dev/null
    done

    run --separate-stderr export_archive --no-media --no-keys
    assert_success
    # Only one room has the old history, whichever comes first.
    others=$(jq -c '[.rooms[] | select(.earlier_history_in)]' <<<"$output")
    refute [ "$(jq length <<<"$others")" = 0 ]
    assert_equal "$(jq -r 'map(.complete) | any' <<<"$others")" false
    holder=$(jq -r '.[0].earlier_history_in' <<<"$others")
    assert_equal "$(jq --arg r "$holder" '[.rooms[] | select(.room_id == $r and .complete)] | length' <<<"$output")" 1
}

@test "an encrypted room replaced by an unencrypted one stays encrypted" {
    token=$(token_of a1)
    old=$room
    room=$(client_api "$token" /createRoom --request POST --data "$(jq -nc --arg r "$old" \
        '{name: "plain", creation_content: {predecessor: {room_id: $r, event_id: "$x"}}}')" | jq -r .room_id)
    client_api "$token" "/rooms/$(jq -rn --arg r "$old" '$r|@uri')/state/m.room.tombstone" \
        --request PUT --data "$(jq -nc --arg r "$room" '{body: "", replacement_room: $r}')" >/dev/null
    run --separate-stderr export_archive --no-media
    assert_success
    assert_equal "$(jq -r '.rooms[0].predecessors[0]' <<<"$output")" "$old"

    # Also when mn finds the room by its name.
    mn_on n1 room create --unencrypted --name plain >/dev/null
    import_archive plain --yes
    assert_failure
    assert_regex "$stderr" "not encrypted"
    import_archive
    assert_success
    new_room=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    state=$(client_api "$(token_of n1)" \
        "/rooms/$(jq -rn --arg r "$new_room" '$r|@uri')/state/m.room.encryption")
    assert_equal "$(jq -r .algorithm <<<"$state")" m.megolm.v1.aes-sha2
}

# direct_with DEVICE USER: the rooms DEVICE's account has as direct chats with USER.
direct_with() {
    local token user_id
    token=$(token_of "$1")
    user_id=$(client_api "$token" /account/whoami | jq -r .user_id)
    client_api "$token" "/user/$user_id/account_data/m.direct" | jq -c --arg u "$2" '.[$u] // []'
}

@test "a direct chat stays one with --direct, else there is a warning" {
    alice_id=$(client_api "$(token_of a1)" /account/whoami | jq -r .user_id)
    client_api "$(token_of a1)" "/user/$alice_id/account_data/m.direct" --request PUT \
        --data "$(jq -nc --arg u "$bob" --arg r "$room" '{($u): [$r]}')" >/dev/null
    other=$(mn_on a1 room create --name other)
    export_archive --no-media >/dev/null

    import_archive --dry-run
    assert_success
    assert_equal "$(grep -c "this is a direct chat" <<<"$stderr")" 1
    assert_regex "$stderr" "\($room\): this is a direct chat"
    group=$(mn_on n1 room create --name group)
    import_archive --room "$room" --into "$group" --dry-run
    assert_success
    assert_regex "$stderr" "but $group is not"

    import_archive --direct "$bob"
    assert_failure
    assert_regex "$stderr" "pick it with --room"
    import_archive --room "$room" --direct "$alice_new"
    assert_failure
    assert_regex "$stderr" "not yourself"

    import_archive --room "$room" --direct "$bob"
    assert_success
    refute_regex "$stderr" "this is a direct chat"
    target=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    assert_equal "$(direct_with n1 "$bob")" "[\"$target\"]"

    # Bob is invited to a direct chat, and can read what was posted before
    # he joined.
    invite=$(client_sync "$(token_of b1)" | jq -c --arg r "$target" --arg u "$bob" \
        '.rooms.invite[$r].invite_state.events[] | select(.type == "m.room.member" and .state_key == $u)')
    assert_equal "$(jq -r .content.is_direct <<<"$invite")" true
    mn_on b1 room join "$target" >/dev/null
    run --separate-stderr mn_on b1 --json messages --room "$target" --limit 100
    assert_success
    assert_equal "$(contents | jq length)" 5

    # A second run goes on there, but not as a chat with someone else.
    import_archive --room "$room" --direct "$bob"
    assert_success
    assert_equal "$(jq -r '.rooms[0].target_room_id' <<<"$output")" "$target"
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 0
    import_archive --room "$room" --direct "$alice"
    assert_failure
    assert_regex "$(jq -r '.rooms[0].error' <<<"$output")" "no direct chat with $alice"

    # If the room is missing in m.direct, a second run adds it.
    client_api "$(token_of n1)" "/user/$alice_new/account_data/m.direct" --request PUT \
        --data '{}' >/dev/null
    import_archive --room "$room" --direct "$bob"
    assert_success
    assert_equal "$(direct_with n1 "$bob")" "[\"$target\"]"

    # Picked by name, it is a new chat, too.
    import_archive "$room" --restart --dry-run
    assert_success
    assert_regex "$stderr" "warning: this is a direct chat"
    import_archive "$room" --direct "$bob" --restart --limit 1 --yes
    assert_success
    assert_regex "$stderr" "into a new direct chat with $bob"
    assert_equal "$(direct_with n1 "$bob" | jq length)" 2
}

@test "an encrypted room is not imported into an unencrypted one" {
    export_archive >/dev/null
    plain=$(mn_on n1 room create --unencrypted --name plain)

    # Neither picked by name, nor in a dry run.
    import_archive "$room" --into "$plain" --yes
    assert_failure
    assert_regex "$stderr" "not encrypted"
    import_archive --into "$plain" --dry-run
    assert_failure
    assert_regex "$(jq -r '.rooms[0].error' <<<"$output")" "not encrypted"

    import_archive --into "$plain"
    assert_failure
    assert_regex "$(jq -r '.rooms[0].error' <<<"$output")" "not encrypted"
}

@test "--limit, --room, --into and --dry-run" {
    other=$(mn_on a1 room create --name other)
    mn_on a1 send --room "$other" "elsewhere" >/dev/null

    run --separate-stderr export_archive --room "$room" --limit 3 --no-media --no-keys
    assert_success
    assert_equal "$(jq -r '.rooms | length' <<<"$output")" 1
    assert_equal "$(jq -r '.rooms[0].complete' <<<"$output")" false
    assert_equal "$(jq -r .room_keys <<<"$output")" 0

    target=$(mn_on n1 room create --name target)
    import_archive --into "$target" --dry-run
    assert_success
    assert_regex "$stderr" "does not have its whole history"
    assert_equal "$(jq -r '.rooms[0].archive_complete' <<<"$output")" false
    assert_equal "$(jq -r '.rooms[0].target_room_id' <<<"$output")" "$target"
    assert_equal "$(jq -r '.rooms[0].messages' <<<"$output")" 3
    assert_equal "$(jq -r '.rooms[0].posted' <<<"$output")" 0
    new_messages "$target"
    assert_equal "$(contents | jq length)" 0

    import_archive --into "$target" --limit 2
    assert_success
    new_messages "$target"
    assert_equal "$(contents | jq length)" 2

    import_archive --room '!unknown:localhost'
    assert_failure
    assert_regex "$stderr" "not in the archive"
}

@test "into a new account on another homeserver" {
    require_homeserver2
    alice_far=$(new_user2 alice)
    mn_on n2 login "$alice_far" --homeserver "$E2E_HOMESERVER2" --device-name n2 \
        <<<"$(password_of "$alice_far")" 2>/dev/null
    export_archive >/dev/null

    run --separate-stderr mn_on n2 --json import "$archive" <<<"secret"
    assert_success
    new_room=$(jq -r '.rooms[0].target_room_id' <<<"$output")
    assert_regex "$new_room" '^!'

    run --separate-stderr mn_on n2 --json messages --room "$new_room" --limit 100
    assert_success
    assert_equal "$(contents | jq length)" 5
    assert_equal "$(contents | jq -r '.[4].filename')" backup.log
    # Posted there, by the new account.
    assert_equal "$(jq -r '[.[] | select(.type == "m.room.message") | .sender] | unique | join(" ")' <<<"$output")" \
        "$alice_far"
}
