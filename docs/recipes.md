# Recipes

The examples assume that `MN_ROOM` is set, see the
[README](../README.md#quick-start).

## Wake someone up

Messages notify according to each reader's settings; a mention makes it a
ping (highlight and sound under the default push rules). Mention people explicitly, or
the whole room with `--mention-room`, which needs the power level for `@room`
notifications (50 by default):

```
$ mn send --mention @alice:example.org "backup failed on nas"
$ mn send --mention-room -n "maintenance in 10 minutes"
```

Names in the text never ping anyone: `mn` always declares its mentions
(`m.mentions`, Matrix 1.7), so a log line that happens to contain someone's
name stays quiet.

## One thread per job

`send` prints the new event ID. Use it as the root of a thread that collects
the details, so the room itself only shows one line per job:

```
$ id=$(mn send "Deploy of v1.4 started")
$ ./deploy.sh > deploy.log 2>&1; mn send --thread "$id" -a deploy.log
$ mn send --thread "$id" -n "Deploy finished ✅"
$ mn messages --thread "$id"
```

`--thread` accepts the root or any event in the thread; `--reply-to` answers a
single message instead.

## A tiny command bot

`mn sync` runs forever and prints each incoming event; with `--json`, one
JSON object per line:

```sh
mn sync -r '#ops:example.org' --json |
  jq --unbuffered -r 'select(.type == "m.room.message" and .sender != "@backupbot:example.org")
                      | .content.body' |
  while read -r body; do
      [ "$body" = "!disk" ] && df -h / | mn send -n
  done
```

## Markdown and images

With `-m`/`--markdown` the body is rendered as Markdown; the message keeps a
plain-text fallback for clients that don't render it. Images sent with
`--attachment` get their dimensions and, above 800px, a thumbnail, so clients
show an inline preview.
