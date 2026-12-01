# mnotify

`mn` sends and reads [Matrix](https://matrix.org) messages from scripts, cron
jobs and headless servers, end-to-end encrypted rooms included. Tables for
people, `--json` for scripts, logs on stderr, non-zero exit on failure.

```
$ backup.sh || echo "Backup on $(hostname) failed" | mn send -r '#ops:example.org'
```

## Quick start

```
$ mn login @backupbot:example.org            # password from the terminal or stdin
$ mn recovery enable                         # keep the printed recovery key
$ mn room join '#ops:example.org'            # after inviting the bot in Element
$ export MN_ROOM='#ops:example.org'          # instead of -r on every command
$ mn send "Hello from $(hostname)"
$ df -h / | mn send --notice
$ mn send -n -m "**backup failed** on \`nas\`"
$ mn send --attachment /var/log/backup.log
```

Without a system keyring (most servers), the secrets go to a `0600` file in
`$XDG_STATE_HOME/mnotify/` and `mn login` says so. Use a dedicated bot account.

## Recipes

Ping people (names in the text never ping, `mn` always sends `m.mentions`):

```
$ mn send --mention @alice:example.org "backup failed on nas"
$ mn send --mention-room -n "maintenance in 10 minutes"
```

One thread per job:

```
$ id=$(mn send "Deploy of v1.4 started")
$ ./deploy.sh > deploy.log 2>&1; mn send --thread "$id" -a deploy.log
$ mn send --thread "$id" -n "Deploy finished ✅"
$ mn messages --thread "$id"
```

A tiny command bot:

```sh
mn sync -r '#ops:example.org' --json |
  jq --unbuffered -r 'select(.type == "m.room.message" and .sender != "@backupbot:example.org")
                      | .content.body' |
  while read -r body; do
      [ "$body" = "!disk" ] && df -h / | mn -p sender send -n
  done
```

Only one `mn` per profile runs at a time (others wait), and `mn sync` holds
its profile, so the bot above sends from a second device in the profile
`sender` (`mn -p sender login ...`).

## Logging in

```
$ mn login @user:example.org                                       # password
$ mn login @user:example.org --qr                                  # OAuth/MAS servers: scan with Element
$ mn login @user:example.org --sso                                 # SSO/SAML, prints an ssh -L line when headless
$ mn login @user:example.org --homeserver https://matrix.example.org   # no .well-known
$ mn -p ops login @ops:example.org                                 # second account in profile "ops"
```

## Encryption

`mn` follows [MSC4153](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/4153-invisible-crypto.md):
room keys only for cross-signed devices, messages from other devices are
ignored. A new account is cross-signed by `mn login`; run `mn recovery enable`
once. For an account set up elsewhere, sign the new device:

```
$ mn recovery recover < recovery-key.txt
$ mn verify          # or: emoji verification, started from Element's session list
```

Older messages are decrypted from the key backup and shown as `[unverified]`.

## Moving to a new account

Before an old homeserver goes away, move all rooms, their history and room
keys to a new account. The old account leaves each room only after the new
one sees all events and has all keys; without that, it stays in the room
forever and DMs turn into groups.

```
$ mn -p old login @alice:old.example.org && mn -p old recovery recover
$ mn -p new login @alice:new.example.org && mn -p new recovery enable
$ mn migrate --from old --to new --dry-run
$ mn migrate --from old --to new             # resumable, run again until done
$ mn -p new room fix-direct                  # later, once DM partners moved too
```

`--room` limits it to some rooms, `--keep-old` skips leaving,
`--allow-incomplete` leaves even if history is missing (e.g. history
visibility `joined`). Both homeservers must federate.

## Commands

| Command | Purpose |
|---|---|
| `login`, `logout`, `clean <user>` | Sessions; `clean` deletes local state only |
| `send` | Text, Markdown, notices, emotes, replies, threads, files; prints the event ID |
| `messages`, `sync` | Read the latest events / follow new ones |
| `room create`, `room join`, `room list`, `room info` | Rooms |
| `redact`, `typing` | Delete an event, typing indicator |
| `verify`, `recovery` | Device verification, key backup |
| `migrate`, `room fix-direct` | Move to a new account |
| `whoami`, `homeserver` | Account and server info |

`mn <command> --help` has every option. Rooms are given as ID or alias.

| Variable | Effect |
|---|---|
| `MN_ROOM` | Default for `-r`/`--room` |
| `MN_PROFILE` | Default for `-p`/`--profile` |
| `MN_NO_KEYRING` | Keep secrets in the `0600` file even if a keyring exists |
| `MN_SLIDING_SYNC=0` | At login: use `/v3/sync` instead of sliding sync |
| `MN_INSECURE` | Skip TLS verification (testing only) |
| `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY` | Proxies, `socks5://` included |
| `RUST_LOG` | Log filter, overrides `-v`/`-q` |

State lives in `$XDG_STATE_HOME/mnotify/<profile>/`, secrets in the system
keyring (service `mnotify` or `mnotify/<profile>`) if there is one.

## Development

```
$ cargo build --release     # Rust 1.93+; use release builds
$ just lint test            # fmt, clippy, unit tests
$ just e2e                  # bats suite against two throwaway Synapses (podman)
```
