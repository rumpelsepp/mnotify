# The export archive format

This describes the file `mn export` writes and `mn import` reads, version 2.
How to use the two commands is in [Export and import](export-import.md);
the code is in [`src/archive/mod.rs`](../src/archive/mod.rs).

## Container

From the outside in:

1. [age](https://age-encryption.org/v1), encrypted with a passphrase (one
   scrypt recipient), in the binary format. `mn import` accepts neither other
   recipients nor ASCII armor.
2. [zstd](https://datatracker.ietf.org/doc/html/rfc8878)
3. tar (GNU, for long file names) with regular files only

So it can be unpacked without `mn`, into an empty directory:

```
$ age -d mn-export-….tar.zst.age | zstd -d | tar x
```

The archive holds decrypted messages, decrypted files and room keys. Its
passphrase is the only protection, and an unpacked copy has none.

age authenticates the whole file: decrypting it fails if a byte was changed or
the end is missing. For an unpacked copy, there are [hashes](#sha256sums).

The default name is `mn-export-<localpart>_<server>-<YYYYmmdd-HHMMSS>.tar.zst.age`
in local time; anything but ASCII letters, digits, `.` and `-` in the user ID
becomes `_`. The name has no meaning for the import.

## Files

| Path | Content |
|---|---|
| `archive.json` | What this is, and an index of the rooms; always the first file |
| `rooms/<room ID>.json` | One room with its history; `/` in the room ID becomes `_` |
| `room_keys.json` | The room keys; `[]` with `--no-keys` |
| `media/<server>/<media ID>` | The file behind `mxc://<server>/<media ID>`; none with `--no-media` |
| `SHA256SUMS` | The hashes of all the files above; always the last file |

All JSON is UTF-8. Fields marked *optional* are left out if they are empty.

### `archive.json`

```json
{
  "format": "mnotify-archive",
  "version": 2,
  "user_id": "@alice:example.org",
  "exported_at": "2026-12-15T15:50:30.123456789Z",
  "rooms": [
    {
      "room_id": "!new:example.org",
      "display_name": "Ops",
      "name": "Ops",
      "is_direct": false,
      "is_encrypted": true,
      "events": 1234,
      "predecessors": ["!old:example.org"],
      "file": "rooms/!new:example.org.json"
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `format` | Always `mnotify-archive` |
| `version` | The version of this format, see [below](#versions) |
| `user_id` | The account that was exported |
| `exported_at` | Start of the export or of the last update (`mn export --update`), RFC 3339 in UTC |
| `rooms` | An index, to look into an archive without reading every room: `events` is their number, `file` the path in the tar, the rest is as in the room's file. The import does not use it. |

### `rooms/<room ID>.json`

| Field | Type | Meaning |
|---|---|---|
| `room_id` | string | The room ID; this counts, not the file name |
| `name` | string or null | The name set in the room |
| `display_name` | string | The name as the account saw it; for a direct chat, the other person |
| `topic` | string or null | |
| `is_direct` | bool | Whether the account has it as a direct chat |
| `is_encrypted` | bool | Also true if only a predecessor was encrypted, or if the server did not say; the import only posts such a room into an encrypted one |
| `members` | object | User ID → display name or null, of everyone with a membership, also those who left. The current name, not the one at the time of a message. |
| `avatar` | object | *Optional.* Content of the `m.room.avatar` event (`url`, `info`); not for direct chats |
| `predecessors` | array of strings | *Optional.* The rooms it was upgraded from whose history is in `events`, newest first |
| `complete` | bool | Whether `events` is the whole history the account could see, see [below](#incomplete-rooms) |
| `errors` | array of strings | *Optional.* What the server failed to deliver, for people to read |
| `events` | array of objects | The timeline, oldest first, beginning with that of the predecessors |

#### Events

The events are as the homeserver delivers them
([`/messages`](https://spec.matrix.org/latest/client-server-api/#get_matrixclientv3roomsroomidmessages)),
of all types: messages, reactions, edits, redacted events, state events. Edits
are not applied; they are events of their own.

- **Decrypted** events have their plaintext `type` and `content` in place of the
  encrypted ones, with `event_id`, `sender`, `origin_server_ts`, `room_id` and
  `unsigned`. Nothing marks them as decrypted, and whether the sender's device
  was verified is not recorded.
- Events the account **could not decrypt** stay as they are: type
  `m.room.encrypted` with a `ciphertext` in the content. Without one, it is a
  redacted event.
- Messages deleted after they were archived have an empty `content` once the
  archive is updated, with the redaction in `unsigned.redacted_because`. They
  keep their decrypted `type`. An update also removes `m.relations` (copies of
  related events) from `unsigned`.
- Events that are not valid JSON are left out; only `mn export` warns about them.
- `room_id` tells the events of a predecessor from the room's own.

### `room_keys.json`

An array of Megolm sessions, the same JSON as in a decrypted
[key export](https://spec.matrix.org/latest/client-server-api/#key-export-format)
of Element and other clients. It has the keys the account had for the exported
rooms and their predecessors, whether or not an event in the archive needs them.

### `media/`

The files of `m.image`, `m.file`, `m.audio` and `m.video` messages and of
stickers, and the avatars of group rooms. Files of encrypted messages are
decrypted: the `key` and `hashes` in the event's `file` are for the original on
the server, not for this copy. To find the file of an event, take
`content.file.url`, or `content.url` if there is no `file`, and replace
`mxc://` with `media/`.

Thumbnails are not archived. A file that could not be downloaded is just
missing; only the report of `mn export` counts those.

### `SHA256SUMS`

One line for each other file in the archive, also `archive.json`, in the format
of `sha256sum`: the SHA-256 of the unencrypted file in hexadecimal, two spaces,
its path.

```
4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945  room_keys.json
```

Every read of an archive by `mn` checks it, `mn import --check` does nothing
else. In the directory of an unpacked archive:

```
$ sha256sum --check --quiet SHA256SUMS
```

The hashes protect against damage. Against tampering, only the passphrase does:
who can change an unpacked copy can change its `SHA256SUMS` as well.

## Incomplete rooms

`complete` is false if

- `--limit` cut the history short (or was reached exactly),
- the server failed to deliver a part of it (then `errors` says so), or
- the history from before a room upgrade is not in this room, because the
  account cannot read the old room or because another room in the archive has
  it.

If the server failed to deliver the room keys from the key backup or the
members, only `errors` says so. `mn import` warns if `complete` is false or
there are `errors`.

Neither shows

- messages the account had no key for: look for `m.room.encrypted` events with
  a `ciphertext`,
- files that could not be downloaded: look for events without their file in
  `media/`,
- events that were left out as invalid JSON, and members of an old room the
  server refused to list.

The report of `mn export` (`--json`) has more than the archive: the numbers of
undecryptable messages and missing files, `missing_predecessors` and
`earlier_history_in`.

## Versions

| Version | Written by | Change |
|---|---|---|
| 1 | `mn` up to 0.4.2 | |
| 2 | later `mn` | `SHA256SUMS` added |

`mn` reads all versions up to its own and refuses newer ones, and another
`format`. `mn export --update` turns an older archive into one of the current
version. Within a version

- new JSON fields may be added; unknown ones are ignored, and `mn` still reads
  archives without them,
- files at other paths may not: the import refuses an archive with them.

Anything else needs a new version.

## Writing archives

What `mn import` needs from an archive another program wrote:

- **Paths** exactly as above, without a leading `./`, and `archive.json` as the
  very first entry. The order of the others does not matter, except that
  `SHA256SUMS` has to be the last one; directory entries are skipped.
- **`archive.json`**: `format`, `version`, `user_id` and `exported_at`.
- **Rooms**: all fields but the optional ones, `name` and `topic`. Leave
  optional fields out instead of setting them to null.
- **Events**: only `m.room.message` and `m.sticker` are posted. They need the
  strings `event_id`, `sender` and `content.body`, messages also
  `content.msgtype`; **others are skipped without a warning**.
  - `event_id` has to be unique in the room and the same in a later archive of
    it: replies and resuming an import depend on it.
  - `origin_server_ts` is in milliseconds; without it, the time is shown as `?`.
  - Without `room_id`, the event belongs to the room itself.
  - An edit is an event with `m.relates_to` (`rel_type` `m.replace` and the
    `event_id` of the original) and `m.new_content` in its content, and the
    `sender` of the original.
- **`room_keys.json`** may be missing. Only keys of the imported rooms and their
  `predecessors` are taken.
- **`SHA256SUMS`** is required in version 2 and has to list all other files. An
  archive without it is one of version 1.

In a directory with these files (list only those that exist):

```
$ find archive.json rooms room_keys.json media -type f -exec sha256sum {} + > SHA256SUMS
$ tar c archive.json rooms room_keys.json media SHA256SUMS | zstd | age -p > archive.tar.zst.age
```

## Examples

In the directory of an unpacked archive:

```
# The rooms with their names and files
$ jq -r '.rooms[] | [.display_name, .events, .file] | @tsv' archive.json

# The text messages of a room, with time and sender
$ jq -r '.events[] | select(.type == "m.room.message")
    | [(.origin_server_ts / 1000 | floor | todate), .sender, .content.body] | @tsv' 'rooms/!new:example.org.json'

# Rooms the import would warn about
$ jq -r 'select((.complete | not) or .errors) | .display_name' rooms/*.json

# Undecryptable messages per room
$ jq -r '[.display_name, ([.events[] | select(.type == "m.room.encrypted" and .content.ciphertext)] | length)] | @tsv' rooms/*.json
```
