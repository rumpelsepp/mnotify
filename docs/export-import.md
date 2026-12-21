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

The files are held in memory until the archive is written; with a lot of large
files, export without them. On a terminal, `mn export` prints its progress to
stderr.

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
non-zero. Export those again later with `--room`, and import them with
`--restart` if you imported the incomplete ones.

## Import

`mn import` creates a room per archived room, with the same name, topic,
encryption and (for group rooms) avatar, and with only you in it; invite others
afterwards.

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
room is only imported into an encrypted one.

| Option | Effect |
|---|---|
| `--room <ROOM_ID>` | Only this room of the archive (repeatable) |
| `--into <ROOM>` | Post into this existing room; needs exactly one archived room |
| `--limit <N>` | Only the latest N messages per room |
| `--no-keys` | Do not import the room keys |
| `--dry-run` | Change nothing, only show what would be imported |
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

### Resuming

What was posted is kept per room in
`$XDG_STATE_HOME/mnotify/<profile>/<user>/import/<room ID>.jsonl`. A second run
continues after the last posted message, in the same room; older messages it
never posted (e.g. after `--limit`) stay out. A room that was upgraded since goes
on in the room its predecessor was imported into.

### Rate limits

Homeservers limit how fast an account may post (Synapse: `rc_message`), so a
long history takes a while. On your own server, an admin can lift the limit for
the account (Synapse admin API: `override_ratelimit`).
