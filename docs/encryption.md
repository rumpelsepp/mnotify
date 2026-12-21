# Encrypted rooms

`mn` follows [MSC4153](https://github.com/matrix-org/matrix-spec-proposals/blob/main/proposals/4153-invisible-crypto.md)
("invisible crypto"): it shares room keys only with cross-signed devices and
ignores encrypted messages from devices that are not cross-signed. Element does
the same in its "exclude insecure devices" mode. A device that is not
cross-signed therefore cannot take part in encrypted rooms, and `mn` refuses to
send there from one.

Messages sent before a device logged in are decrypted with room keys from the
server-side key backup, once recovery is set up on the device. As in Element,
the backup cannot prove which device a key came from, so the sender of these
messages is not authenticated; `messages` and `sync` mark them `[unverified]`
(Element shows a grey shield).

**New account** (e.g. a dedicated bot account): `mn login` creates the
cross-signing keys and signs its device itself. Then store them in secret
storage once, so that later logins can be signed as well, and keep the printed
recovery key:

```
$ mn recovery enable
EsT ...
```

**Account that already has cross-signing** (e.g. set up in Element): `mn login`
warns that the new device is not cross-signed. Sign it with the recovery key...

```
$ mn recovery recover < recovery-key.txt
```

...or verify it from another signed-in device: run `mn verify` and leave it
running. The other device shows no prompt by itself; open its session list
(in Element: Settings > Sessions), select the mnotify session (the device ID
`mn verify` prints) and choose "Verify". Then compare the emojis on both sides
and confirm. `mn verify --device <DEVICE_ID>` starts it from this side
instead. Either way, `mn verify` then waits until the other device has shared
the cross-signing keys and the key-backup key (at most a minute), says so and
exits; no Ctrl-C needed. A device that has them already stays online for ten
seconds, so that the other one can fetch them.

`mn recovery status` reports the current state.
