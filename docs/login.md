# Logging in

Always use the complete Matrix ID including the domain, e.g.
`@user:example.org`. `mn` finds the homeserver via the domain's
`.well-known/matrix/client`, falling back to `https://example.org`. If your
homeserver lives elsewhere and has no `.well-known`, name it:

```
$ mn login @user:example.org --homeserver https://matrix.example.org
```

## Password

```
$ mn login @user:example.org
```

`mn` reads the password interactively, or from stdin when it is not a
terminal (`mn login … < pwfile`). There is deliberately no command-line option
for it: it would end up in `ps` and the shell history.

## QR code (OAuth 2.0 / MAS homeservers)

Homeservers backed by a next-generation auth server (OAuth 2.0 / MAS, e.g.
matrix.org) no longer accept password logins from new clients. Instead:

```
$ mn login @user:example.org --qr
```

`mn` prints a QR code in the terminal (this works over SSH). Open an already
signed-in Element, choose "Link new device" / "Sign in with QR code", scan the
terminal, and type the two-digit check code Element shows back into `mn`.

## Device code (OAuth 2.0 / MAS homeservers)

Without another signed-in device, or if the homeserver does not support QR code
login:

```
$ mn login @user:example.org --device-code
```

`mn` prints a URL and a code. Open the URL in a browser on any device, sign in,
check that it shows the same code, and approve the login; `mn` waits for it.
Unlike the QR code login, this does not cross-sign the new device: run
`mn recovery recover` or `mn verify` afterwards (see
[Encryption](encryption.md)).

## SSO / SAML

If your homeserver has an SSO button on the Element login page (enterprise
SAML, OIDC, ...):

```
$ mn login @user:example.org --sso
```

`mn` prints the homeserver's SSO URL and waits for the browser redirect on a
local port. Open the URL, sign in, done. On a headless box, forward the port
first (the command prints the exact `ssh -L ...` line). Use `--idp <id>` to
skip the server's identity-provider picker.

## Profiles

Each profile holds one login; `mn logout` ends the session on the server and
deletes the local state of that profile. Without `-p`/`--profile` (or
`MN_PROFILE`), `mn` uses the profile `default`. Any other name selects a profile
of its own, with its own login, store and lock:

```
$ mn login @alerts:example.org
$ mn -p ops login @ops:example.org
$ mn -p ops send --room '#ops:example.org' 'deploy done'
```

A profile can also hold a second device of the same account, e.g. one that
sends while `mn sync` runs in the default profile (see
[Concurrent invocations](configuration.md#concurrent-invocations)). Profile names consist of
ASCII letters, digits, `-`, `_` and `.`, and do not start with `.`.

Logins made with older `mn` versions are not migrated: `mn` asks you to remove
them with `mn clean @user:example.org` and to log in again.
