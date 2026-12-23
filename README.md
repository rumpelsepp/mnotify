# mnotify

`mnotify` is a small command line client for [Matrix](https://matrix.org),
built for one job: **getting messages from scripts, cron jobs and headless
servers into a Matrix room**, end-to-end encrypted rooms included. It can read
too, so simple bots are a shell loop away.

The binary is called `mn`. It prints tables and plain text for people and,
with `--json`, JSON for scripts; logs go to stderr and failures exit non-zero,
so it composes with `jq` and `set -e`.

```
$ backup.sh || echo "Backup on $(hostname) failed" | mn send -r '#ops:example.org'
$Kx0…
```

`mnotify` is deliberately not a full chat client: no UI, no calls, no spaces,
no room management beyond creating and joining rooms.

## Features

- **Send** text, Markdown, notices, files and images with `mn send`, as a
  reply, in a thread, or with a mention that pings people's phones; see
  [Recipes](docs/recipes.md)
- **Read** a room's latest messages with `mn messages`, or follow new ones as
  they arrive with `mn sync`, e.g. for a bot
- **Rooms**: create, join, list and inspect them with `mn room`. A room is given
  by its ID, its alias or a `matrix.to` link, as clients copy it
- **Encryption** works out of the box for new accounts. `mn verify` and
  `mn recovery` cover emoji verification and key backup for existing ones; see
  [Encrypted rooms](docs/encryption.md)
- **Login** with a password, SSO, or a QR code scanned with a signed-in device
  (no browser-based OAuth flow yet); several accounts side by side in profiles;
  see [Logging in](docs/login.md)
- **Export and import** rooms with history, files and room keys, e.g. to move to
  another homeserver; see [Export and import](docs/export-import.md)
- **Made for scripts**: `--json` for every command, and `mn send` prints just the
  event ID. Concurrent invocations queue up, and secrets go to the system
  keyring or a `0600` file; see [Configuration](docs/configuration.md)

`mn --help` lists all commands, `mn <command> --help` their options.

## Documentation

- [Logging in](docs/login.md): password, QR code, SSO, profiles
- [Encrypted rooms](docs/encryption.md): cross-signing, recovery, verification.
  Read this if the account already uses encryption elsewhere.
- [Recipes](docs/recipes.md): mentions, threads, a bot
- [Export and import](docs/export-import.md), and the
  [archive format](docs/archive-format.md)
- [Configuration](docs/configuration.md): environment variables, files,
  keyring, concurrent invocations
- [Development](docs/development.md): build and tests

## Install

Each [release](https://github.com/rumpelsepp/mnotify/releases) after 0.4.3 comes
with a binary for Linux on amd64 (glibc 2.36 or newer, e.g. Debian 12):

```
$ curl -LO https://github.com/rumpelsepp/mnotify/releases/latest/download/mn-linux-amd64.tar.gz
$ tar -xzf mn-linux-amd64.tar.gz mn
$ install -D mn ~/.local/bin/mn
```

For anything else, [build it yourself](#build).

## Quick start

The typical setup is a dedicated bot account that lives on the server and
posts into a room you are in.

**1. Create a bot account** on your homeserver (e.g. `@backupbot:example.org`)
with Element or your server's admin tools.

**2. Log in on the server.** A server usually has no desktop keyring; `mn`
notices that and keeps its secrets in a file readable only by you:

```
$ mn login @backupbot:example.org
password:
warning: no system keyring in use; the access token and the store passphrase are kept in plain text in ~/.local/state/mnotify/default/@backupbot:example.org/session.json (mode 0600). Anyone who can read this file can act as @backupbot:example.org.
```

In scripts, pass the password on stdin (`mn login … < pwfile`). If your
homeserver uses SSO or OAuth 2.0 (e.g. matrix.org), see
[Logging in](docs/login.md).

**3. Invite the bot** to your room in Element, then accept the invite on the
server:

```
$ mn room join '#ops:example.org'
!abc…:example.org
```

**4. Send.** Text as argument or on stdin, optionally as Markdown, optionally
as a notice (`m.notice`, the Matrix convention for automated messages:
clients render it less prominently and bots must not reply to it):

```
$ mn send -r '#ops:example.org' "Hello from $(hostname)"
$ df -h / | mn send -r '#ops:example.org' --notice
$ mn send -r '#ops:example.org' -n -m "**backup failed** on \`nas\`"
$ mn send -r '#ops:example.org' --attachment /var/log/backup.log
```

Set `MN_ROOM` once instead of repeating `-r`:

```
$ export MN_ROOM='#ops:example.org'
$ uptime | mn send
```

More examples, such as pinging people, one thread per job and a tiny command
bot, are in the [recipes](docs/recipes.md).

## Build

```
$ cargo build --release
```

Requires Rust 1.96 or newer. Use a release build: a debug build takes seconds
to open the encrypted store on every invocation. Tests and more:
[Development](docs/development.md).
