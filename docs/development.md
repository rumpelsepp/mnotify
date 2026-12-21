# Development

## Build

```
$ cargo build --release
```

Requires Rust 1.96 or newer (Rust edition 2024, matrix-sdk 0.20). Use a release
build: a debug build is large (see
[#18](https://github.com/rumpelsepp/mnotify/issues/18)) and takes seconds to
open the encrypted store on every invocation. TLS is always
[rustls](https://github.com/rustls/rustls).

## Tests

The [justfile](../justfile) has the common entry points (`just` lists them):

```
$ just lint       # cargo fmt --check, clippy
$ just test       # unit and CLI tests
$ just e2e        # build, start Synapse, run the e2e suite twice, stop Synapse
$ just ci         # all of the above
```

`tests/e2e` holds a [bats](https://bats-core.readthedocs.io/) suite that runs
the release binary against a throwaway Synapse in a podman container
(`PODMAN=docker` works too), plus a second one it federates with for what
involves two homeservers. It needs `bats`, `bats-assert`, `bats-support`, `jq`,
`curl` and [`uv`](https://docs.astral.sh/uv/) (test users are created with
[synadm](https://codeberg.org/synadm/synadm) via `uvx`). It runs once with
sliding sync and once with `/v3/sync`; while Synapse is up
(`just synapse-up`), `just e2e-run v3 tests/e2e/room-create.bats` runs a
single file.

There is one file per command, named after it (`mn room create` is
`room-create.bats`); `mn-*.bats` cover what applies to all commands
(`--json`, profiles, concurrent invocations, other global options).
Every test creates its own users and keeps each device's state in its own
temporary `XDG_STATE_HOME`, so all tests share one homeserver but no state.
