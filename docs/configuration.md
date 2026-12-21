# Configuration and local state

## Environment Variables

### `MN_ROOM`

Default room for every command that takes `-r`/`--room`.

### `MN_NO_KEYRING`

`mnotify` stores the session (access/refresh token) and the passphrase of the
encrypted state store in the system keyring via the
[Secret Service API](https://specifications.freedesktop.org/secret-service/latest/).
If no keyring is usable at the first login (no session bus or no Secret
Service, as on most servers), it falls back to
`$XDG_STATE_HOME/mnotify/$PROFILE/$USER_ID/session.json` (mode `0600`) automatically,
and `mn login` prints a warning. Once that file exists it is always used. Set
`MN_NO_KEYRING` to use the file even where a keyring is available.

Anyone who can read that file can act as the account, so use a dedicated bot
account and a dedicated system user.

If you logged in where a keyring was available (e.g. on the desktop) and later
run `mn` where it is not (e.g. over SSH without a session bus), `mn` refuses to
continue rather than creating a new store passphrase. Run it from the desktop
session, or start over with `mn clean` and log in again.

### `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`

Standard proxy variables, honoured for all Matrix requests (`socks5://`
proxies included).

### `MN_SLIDING_SYNC`

Set to `0` during `mn login` to make that login use `/v3/sync` even where the
homeserver offers sliding sync. The choice holds until `mn logout`.

### `MN_INSECURE`

Disable TLS verification. Only for testing.

### `MN_PROFILE`

Default for `-p`/`--profile`.

### `RUST_LOG`

Standard [`tracing`](https://docs.rs/tracing-subscriber/latest/tracing_subscriber/filter/struct.EnvFilter.html)
filter, e.g. `RUST_LOG=matrix_sdk=debug`. Overrides `-v`/`-q`.

## Files

`mnotify` conforms to the
[XDG Base Directory Specification](https://specifications.freedesktop.org/basedir-spec/basedir-spec-latest.html).

All state lives in one directory per profile, `$XDG_STATE_HOME/mnotify/$PROFILE/`
(`$PROFILE` is `default` without `-p`):

- `$PROFILE/meta.json` -- which user is logged in, and its homeserver URL.
- `$PROFILE/$USER_ID/session.json` -- session + store passphrase, only if no keyring is used.
- `$PROFILE/$USER_ID/store/` -- the SQLite state/crypto store, encrypted with the store passphrase.
- `$PROFILE/$USER_ID/lock` -- held by the running `mn` process, see [Concurrent invocations](#concurrent-invocations).
- `$PROFILE/$USER_ID/import/$ROOM_ID.jsonl` -- progress of `mn import`, see [Export and import](export-import.md).

In the system keyring, the secrets are stored under the service `mnotify`
(profile `default`) or `mnotify/$PROFILE`, with the user ID as the account.

State from an `mn` before profiles (`meta.json` and the user directories
directly in `$XDG_STATE_HOME/mnotify/`) is moved into the profile `default` on
the first run; `mn` says so on stderr.

## Concurrent invocations

Only one `mn` process per profile and account runs at a time; others wait
until it exits. Each process keeps the account's Olm sessions in memory, and two of
them encrypting with the same session at once make the receiver lose room
keys, i.e. messages it can never decrypt. Overlapping cron jobs or a burst of
`mn send` from a script are therefore serialized; with `-vv`, a waiting process
logs the PID it waits for, and after ten seconds it warns anyway.

`mn sync` and `mn verify` hold the lock for as long as they run, so a script
that reacts to `mn sync` output with `mn send` in the same profile blocks. Log
in a second device of the account for the sender in a profile of its own
(`mn -p sender login ...`) and send with `mn -p sender send ...`.
