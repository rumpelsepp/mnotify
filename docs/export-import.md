# Export and import

`mn export` writes the joined rooms into one file, encrypted with a passphrase
via [age](https://age-encryption.org). `mn import` posts the messages of such
an archive as yourself into rooms, e.g. after moving to a new account on
another homeserver:

```
$ mn -p old recovery recover                     # so the room keys come from the key backup
$ mn -p old export                              # asks for a passphrase (or reads it from stdin)
…
written to mn-export-alice_example.org-20261215-165030.tar.zst.age
$ mn -p new import mn-export-alice_….tar.zst.age --dry-run  # what would be imported where
$ mn -p new import mn-export-alice_….tar.zst.age
```

## Export

The archive holds the history as far back as the account can see it, the files
in it, the avatars of group rooms and the room keys. The messages in it are
decrypted, so keep it as safe as the account. Messages the account cannot
decrypt stay encrypted; the report counts them.

Without a file name, `mn export` names the archive after the account and the
time and writes it into the current directory, or into the directory given. It
can be unpacked without `mn`, see [the archive format](archive-format.md).

| Option | Effect |
|---|---|
| `--room <ROOM>` | Only this room (repeatable) |
| `--limit <N>` | Only the latest N events per room, including the rooms it replaced |
| `--no-media` | Leave out the files |
| `--no-keys` | Leave out the room keys |
| `--force` | Replace an existing file |
| `--update` | Add what is new to an existing archive, see [below](#updating-an-archive) |

On a terminal, `mn export` prints its progress to stderr.

### Interrupted exports

`mn export` works room by room and writes each room to disk before it fetches
the next one, and each file as soon as it is downloaded. Until the archive is
complete, all that is in the directory `<archive>.partial` next to it. If the
export is interrupted (Ctrl-C, a crash, a reboot), **repeat the same
command**:

- Finished rooms are not fetched again; messages sent to them since then come
  with the next `--update`.
- In the room it was at, the history is fetched again, but not the files (except
  for the last 64 MB or so).
- Without a file name, `mn export` finds the interrupted export of the account
  in the directory by itself.
- What the server did not deliver (see the report) is not tried again; complete
  it with `--update` afterwards.
- It needs the same passphrase and the same options. To start over instead,
  delete the directory.

**Nothing is written to disk unencrypted.** The parts are encrypted with a key made
for this export, which is stored encrypted with your passphrase. What the
directory does show is the number of rooms and how large they are.

At the end, the parts are put together as the archive and deleted, so an export
needs free space for about twice the size of the archive; an update, for the new
archive and the parts besides the old archive.

The messages of one room at a time are held in memory, and one file. An update
also holds the messages (not the files) of the archive in memory, and an import
the whole archive.

### Checking an archive

```
$ mn import mn-export-alice_….tar.zst.age --check    # asks for its passphrase
OK: archive of @alice:example.org, exported at 2026-12-15T15:50:30Z
42 rooms (1 incomplete), 123456 events, 789 files, 3210 room keys
the encryption and all SHA-256 hashes are intact
```

This reads the whole archive, without a login or the network, and fails if a
part of it is damaged or missing. Import and update check it, too.

### Upgraded rooms

A room that was upgraded to a new room version takes the history of the rooms
it replaced along, as far as the account knows them; those are not exported on
their own then. If several rooms replaced the same one, only one of them takes
its history along; the report names it for the others. A replaced room the
account cannot read is named, too, but is no failure: exporting again would
not help.

### Incomplete rooms

If the homeserver fails to deliver a room's history (e.g. it times out
backfilling a large federated room), `mn` retries with smaller pages, then
keeps what it got and goes on with the next room; the same goes for a room's
keys and its member list. Finally it names the incomplete rooms and exits
non-zero. Complete them later with `--update`, and import them with
`--restart` if you imported the incomplete ones.

### Updating an archive

`mn export --update <file>` adds to an archive what is new since, instead of
fetching the whole history again:

```
$ mn export --update mn-export-alice_….tar.zst.age    # asks for its passphrase
```

- Rooms that are not in the archive yet are exported in full, and rooms that are
  incomplete in it are completed, also those cut by `--limit`. Files and room
  keys that were missing are tried again.
- Names, topics and members are brought up to date. Messages deleted since are
  removed from the archive, with their files.
- What the account can no longer read stays, e.g. rooms it has left; so do the
  rooms that `--room` leaves out. The report names the rooms kept as they were.
- If the server fails before it has delivered everything new in a room, the
  archive keeps the room's previous history. The next update tries again.
- Events that reached the homeserver late, e.g. from another one that was
  offline, are only noticed among the latest 200 or so events the archive has of
  a room. To be sure to get older ones, make a new export.

The new archive replaces the old one only once it is written completely. If
`mn` is interrupted before, the old one stays as it was, and repeating the
command [goes on](#interrupted-exports).
`mn import` of the updated archive continues where the last import stopped, see
[Resuming](#resuming).

## Import

`mn import` creates a room per archived room, with the same name, topic,
encryption and (for group rooms) avatar, and with only you in it; invite others
afterwards. For a direct chat, see [below](#direct-chats).

On a terminal, `mn import` prints its progress to stderr: each room, and every
100 posted messages.

- Every message starts with its sender and time, `[2024-05-01 14:03] Bob: …`.
  Its original sender, room and event ID are kept in `org.mnotify.import` in
  its content.
- Edits are applied, replies and threads point at the imported messages, emotes
  become text.
- Files are uploaded again. Archived without files, messages link to the
  originals, as long as the old server has them.
- Reactions, other room state and undecryptable messages are left out.
- The room keys go into the account and its key backup: with them, the new
  account can read the old rooms if it joins them.

If a room is not complete in the archive (see above; also after
`mn export --limit`), the import warns before it posts anything. An encrypted
room is only imported into an encrypted one, also with `--into` or by name.

| Option | Effect |
|---|---|
| `--room <ROOM_ID>` | Only this room of the archive (repeatable) |
| `--into <ROOM>` | Post into this existing room; needs exactly one archived room |
| `--direct <USER_ID>` | Make the new room a [direct chat](#direct-chats) with this user; needs exactly one archived room |
| `--limit <N>` | Only the latest N messages per room |
| `--no-keys` | Do not import the room keys |
| `--dry-run` | Change nothing, only show what would be imported |
| `--check` | Only check that the archive is intact, see [above](#checking-an-archive) |
| `--restart` | Forget an earlier import and start over, in a new room unless `--into` |
| `--yes` | Do not ask before importing a room picked by name |

### A single room by name

`mn import <file> "Bob"` finds the archived room of that name; for a direct
chat, that is the other person. A part of the name does too if it is unique; if
several rooms have the name, give the room ID with `--room`. `archive.json` in
the archive lists its rooms with their names.

The messages go into the room given with `--into`, else the one of an earlier
run, else your room of the same name, else a new one. `mn` shows both rooms
with their latest messages, warns if the target has messages already, and asks
before it imports.

### Direct chats

The other person may have another user ID by now, so `mn` does not guess it. An
archived direct chat becomes a normal room, with a warning, unless you say
whom it is with:

```
$ mn import <file> "Bob" --direct @bob:example.org
```

This creates a new direct chat and **invites that person right away**, so they
can read the imported messages. As in any direct chat, they get the same rights
in the room as you. To use a direct chat you already have, pass it
with `--into`; `mn` warns if that room is no direct chat.

### Resuming

What was posted is kept per room in
`$XDG_STATE_HOME/mnotify/<profile>/<user>/import/<room ID>.jsonl`. A second run
continues after the last posted message, in the same room; older messages it
never posted stay out, e.g. after `--limit`, or if they were undecryptable or
missing until the archive was updated; `--restart` posts everything. A room that
was upgraded since goes on in the room its predecessor was imported into.

### Rate limits

Homeservers limit how fast an account may post (Synapse: `rc_message`), so a
long history takes a while: `mn` waits as long as the server asks, and says so
on the terminal. On your own server, an admin can lift the limit for
the account (Synapse admin API: `override_ratelimit`).
