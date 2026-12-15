//! `mn import`: post the messages of an `Archive` into rooms, as the
//! importing account. Each message gets its original sender and time in
//! front; replies and threads point at the imported messages, edits are
//! applied to the message they edit, files are uploaded again.
//!
//! Resumable: the messages posted so far are kept per archived room in a
//! file in the importing profile, and a run continues after the last one.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use jiff::tz::TimeZone;
use matrix_sdk::Room;
use matrix_sdk::RoomState;
use matrix_sdk::ruma::events::Mentions;
use matrix_sdk::ruma::events::room::message::TextMessageEventContent;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedTransactionId, RoomId};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tracing::info;

use super::{Archive, ArchivedRoom, KeyFile, MEDIA_TYPES, content_media, random_passphrase};
use crate::client::room::attachment_config;
use crate::client::{Client, NewRoom};
use crate::output::{self, Output};

/// Where an imported message comes from, in its content.
const ORIGIN_KEY: &str = "org.mnotify.import";

const HTML: &str = "org.matrix.custom.html";

/// PBKDF2 rounds of the key file handed to the SDK; it has a random
/// passphrase and is deleted right after, so the default 500000 would only
/// cost time.
const KEY_FILE_ROUNDS: u32 = 10_000;

pub(crate) struct Options {
    /// Only these rooms of the archive; all if empty.
    pub(crate) rooms: Vec<OwnedRoomId>,
    /// Post into this room instead of a new one.
    pub(crate) into: Option<Room>,
    /// Only the latest messages per room.
    pub(crate) limit: Option<usize>,
    pub(crate) keys: bool,
    /// Forget an earlier import of the rooms and start over.
    pub(crate) restart: bool,
    pub(crate) dry_run: bool,
}

#[derive(Serialize)]
pub(crate) struct RoomReport {
    /// The room in the archive.
    room_id: OwnedRoomId,
    name: String,
    /// The room the messages go to; none yet if a new one is to be created.
    target_room_id: Option<OwnedRoomId>,
    /// The messages to import, after `--limit`.
    messages: usize,
    /// Of those, posted by earlier runs.
    posted_before: usize,
    /// Posted by this run.
    posted: usize,
    /// Messages that stayed encrypted in the archive; they are left out.
    undecryptable: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    /// Room keys new to this account; none if not imported.
    room_keys: Option<usize>,
    rooms: Vec<RoomReport>,
}

impl Report {
    pub(crate) fn failed(&self) -> usize {
        self.rooms.iter().filter(|r| r.error.is_some()).count()
    }
}

impl Output for Report {
    fn human(&self) -> String {
        let mut table = output::table();
        table.set_header(vec![
            "NAME",
            "ROOM ID",
            "TARGET",
            "MESSAGES",
            "POSTED",
            "UNDECRYPTABLE",
            "ERROR",
        ]);
        for room in &self.rooms {
            table.add_row(vec![
                room.name.clone(),
                room.room_id.to_string(),
                room.target_room_id
                    .as_ref()
                    .map_or_else(|| "(new room)".to_owned(), ToString::to_string),
                room.messages.to_string(),
                (room.posted_before + room.posted).to_string(),
                room.undecryptable.to_string(),
                room.error.clone().unwrap_or_default(),
            ]);
        }
        match self.room_keys {
            Some(keys) => format!(
                "{table}
{keys} room keys imported"
            ),
            None => table.to_string(),
        }
    }
}

pub(crate) async fn import(
    client: &Client,
    mut archive: Archive,
    opts: &Options,
) -> anyhow::Result<Report> {
    let room_keys = std::mem::take(&mut archive.room_keys);
    let rooms: Vec<&ArchivedRoom> = if opts.rooms.is_empty() {
        archive.rooms.iter().collect()
    } else {
        opts.rooms
            .iter()
            .map(|id| {
                archive
                    .rooms
                    .iter()
                    .find(|r| r.room_id == *id)
                    .with_context(|| format!("{id} is not in the archive"))
            })
            .collect::<anyhow::Result<_>>()?
    };
    if opts.into.is_some() && rooms.len() != 1 {
        bail!(
            "--into takes the messages of one room, the archive has {}; pick it with --room",
            rooms.len()
        );
    }

    let room_keys = if opts.keys && !opts.dry_run {
        let ids: HashSet<&RoomId> = rooms.iter().map(|r| &*r.room_id).collect();
        Some(
            import_keys(client, room_keys, &ids)
                .await
                .context("pass --no-keys to import the messages without them")?,
        )
    } else {
        None
    };

    let tz = TimeZone::system();
    let mut reports = Vec::new();
    for room in rooms {
        let plan = plan(room, &tz);
        let mut report = RoomReport {
            room_id: room.room_id.clone(),
            name: room.display_name.clone(),
            target_room_id: None,
            messages: 0,
            posted_before: 0,
            posted: 0,
            undecryptable: plan.undecryptable,
            error: None,
        };
        let result = import_room(client, &archive, room, plan.messages, opts, &mut report).await;
        report.error = result.err().map(|e| format!("{e:#}"));
        reports.push(report);
    }
    Ok(Report {
        room_keys,
        rooms: reports,
    })
}

async fn import_room(
    client: &Client,
    archive: &Archive,
    room: &ArchivedRoom,
    mut messages: Vec<Message>,
    opts: &Options,
    report: &mut RoomReport,
) -> anyhow::Result<()> {
    let mut progress = Progress::load(client, &room.room_id)?;
    if opts.restart {
        progress.forget(opts.dry_run)?;
    }

    if let Some(limit) = opts.limit {
        messages.drain(..messages.len().saturating_sub(limit));
    }
    // After the last message an earlier run posted, also with gaps: the
    // order in the room has to stay the original one.
    let start = messages
        .iter()
        .rposition(|m| progress.posted.contains_key(&m.source_id))
        .map_or(0, |i| i + 1);
    report.messages = messages.len();
    report.posted_before = messages
        .iter()
        .filter(|m| progress.posted.contains_key(&m.source_id))
        .count();

    let target = match (&progress.target, &opts.into) {
        (Some(earlier), Some(into)) if earlier != into.room_id() => {
            bail!("already imported into {earlier}; pass --restart to start over in another room")
        }
        (Some(earlier), _) => Some(
            client
                .get_room(earlier)
                .filter(|r| r.state() == RoomState::Joined)
                .with_context(|| {
                    format!(
                        "not in {earlier}, the room of an earlier import; pass --restart to \
                         start over"
                    )
                })?,
        ),
        (None, into) => into.clone(),
    };
    report.target_room_id = target.as_ref().map(|r| r.room_id().to_owned());
    if let Some(target) = &target
        && room.is_encrypted
        && !target.latest_encryption_state().await?.is_encrypted()
    {
        bail!(
            "{} is not encrypted, but the archived room was; the messages (and the keys \
             of its files) would be readable by the server",
            target.room_id()
        );
    }
    if opts.dry_run {
        return Ok(());
    }

    let target = match target {
        Some(target) => target,
        None => {
            client
                .create_room(NewRoom {
                    name: Some(
                        room.name
                            .clone()
                            .unwrap_or_else(|| room.display_name.clone()),
                    ),
                    topic: room.topic.clone(),
                    alias: None,
                    invite: Vec::new(),
                    public: false,
                    encrypted: room.is_encrypted,
                })
                .await?
        }
    };
    if progress.target.is_none() {
        progress.set_target(target.room_id())?;
    }
    report.target_room_id = Some(target.room_id().to_owned());

    for message in &messages[start..] {
        let event_id = post(
            &target,
            archive,
            room,
            message,
            &progress.posted,
            &progress.run,
        )
        .await
        .with_context(|| format!("cannot post {}", message.source_id))?;
        progress.record(&message.source_id, &event_id)?;
        report.posted += 1;
    }
    info!(
        "{}: {} messages posted into {}",
        room.room_id,
        report.posted,
        target.room_id()
    );
    Ok(())
}

/// Post one message; a file is uploaded again if the archive has it.
async fn post(
    target: &Room,
    archive: &Archive,
    room: &ArchivedRoom,
    message: &Message,
    posted: &HashMap<String, String>,
    run: &str,
) -> anyhow::Result<OwnedEventId> {
    let mut extra = Map::new();
    if let Some(relation) = message.relates_to.as_ref().and_then(|r| remap(r, posted)) {
        extra.insert("m.relates_to".into(), relation);
    }
    extra.insert(
        ORIGIN_KEY.into(),
        json!({
            "room_id": room.room_id,
            "event_id": message.source_id,
            "sender": message.sender,
            "origin_server_ts": message.origin_server_ts,
        }),
    );
    // The same transaction ID for the same message within an import: if a
    // post is repeated soon after its answer got lost, the server does not
    // post it twice (Synapse remembers them for a while, per login). A
    // restarted import has a new `run` and really posts again.
    let txn_id = OwnedTransactionId::from(format!("mn-import-{run}-{}", message.source_id));

    let content = &message.content;
    let text = |key: &str| content.get(key).and_then(Value::as_str);
    let file = MEDIA_TYPES
        .contains(&text("msgtype").unwrap_or_default())
        .then(|| content_media(&Value::Object(content.clone())))
        .flatten()
        .and_then(|(uri, _)| archive.media.get(&uri));
    if let Some(data) = file {
        let filename = text("filename").unwrap_or("file");
        let content_type = content
            .get("info")
            .and_then(|i| i["mimetype"].as_str())
            .and_then(|m| m.parse().ok())
            .unwrap_or_else(|| mime_guess::from_path(filename).first_or_octet_stream());
        let mut config = attachment_config(&content_type, data.as_bytes());
        config.txn_id = Some(txn_id);
        config.caption = Some(TextMessageEventContent::html(
            text("body").unwrap_or_default(),
            text("formatted_body").unwrap_or_default(),
        ));
        config.mentions = Some(Mentions::new());
        config.extra_content = Some(extra);
        let response = target
            .send_attachment(filename, &content_type, data.as_bytes().to_vec(), config)
            .await?;
        return Ok(response.event_id);
    }

    let mut content = content.clone();
    content.extend(extra);
    // Nobody is notified: the names in front would match the legacy push
    // rules that look for display names in the body.
    content.insert("m.mentions".into(), json!({}));
    let response = target
        .send_raw("m.room.message", Value::Object(content))
        .with_transaction_id(&txn_id)
        .await?;
    Ok(response.response.event_id)
}

/// Import the room keys of `rooms` into this account and, if it has one,
/// its key backup. Returns the number of keys that were new.
async fn import_keys(
    client: &Client,
    keys: Vec<ExportedRoomKey>,
    rooms: &HashSet<&RoomId>,
) -> anyhow::Result<usize> {
    let keys: Vec<_> = keys
        .into_iter()
        .filter(|k| rooms.contains(&*k.room_id))
        .collect();
    if keys.is_empty() {
        return Ok(0);
    }
    let file = KeyFile::create(client)?;
    let passphrase = random_passphrase();
    let export = matrix_sdk_crypto::encrypt_room_key_export(&keys, &passphrase, KEY_FILE_ROUNDS)?;
    fs::write(&file.path, export).with_context(|| format!("write {}", file.path.display()))?;
    let result = client
        .encryption()
        .import_room_keys(file.path.clone(), &passphrase)
        .await
        .context("cannot import the room keys")?;

    let backups = client.encryption().backups();
    if backups.are_enabled().await {
        backups
            .wait_for_steady_state()
            .await
            .context("cannot upload the room keys to the key backup")?;
    }
    Ok(result.imported_count)
}

/// A message of the archive, ready to post.
#[derive(Debug)]
struct Message {
    /// Its event ID in the archive.
    source_id: String,
    sender: String,
    origin_server_ts: Option<i64>,
    /// What to post: latest edit applied, sender and time in front, no
    /// relation, no mentions.
    content: Map<String, Value>,
    /// The relation in the archive, to the event IDs there.
    relates_to: Option<Value>,
}

#[derive(Debug, Default)]
struct Plan {
    messages: Vec<Message>,
    /// Messages that stayed encrypted in the archive.
    undecryptable: usize,
}

/// The messages of an archived room, oldest first. Times are shown in `tz`.
fn plan(room: &ArchivedRoom, tz: &TimeZone) -> Plan {
    // The latest edit of each message by each sender; only those by the
    // message's own sender count.
    let mut edits: HashMap<(&str, &str), &Value> = HashMap::new();
    for event in &room.events {
        let relation = &event["content"]["m.relates_to"];
        if event["type"] == "m.room.message"
            && relation["rel_type"] == "m.replace"
            && let Some(edited) = relation["event_id"].as_str()
            && let Some(new_content) = event["content"].get("m.new_content")
        {
            edits.insert(
                (edited, event["sender"].as_str().unwrap_or_default()),
                new_content,
            );
        }
    }

    let mut plan = Plan::default();
    for event in &room.events {
        let content = &event["content"];
        let kind = event["type"].as_str().unwrap_or_default();
        // Redacted, its ciphertext gone, it is no message either.
        if kind == "m.room.encrypted" && content["ciphertext"].is_string() {
            plan.undecryptable += 1;
            continue;
        }
        if !matches!(kind, "m.room.message" | "m.sticker")
            || content["m.relates_to"]["rel_type"] == "m.replace"
        {
            continue;
        }
        let (Some(source_id), Some(sender)) =
            (event["event_id"].as_str(), event["sender"].as_str())
        else {
            continue;
        };
        // Redacted messages have no content left; an edit must not bring
        // one back.
        if !content.get("body").is_some_and(Value::is_string) {
            continue;
        }
        let latest = edits.get(&(source_id, sender)).copied().unwrap_or(content);
        let Value::Object(mut new) = latest.clone() else {
            continue;
        };
        if kind == "m.sticker" {
            new.insert("msgtype".into(), "m.image".into());
        }
        if !new.get("body").is_some_and(Value::is_string)
            || !new.get("msgtype").is_some_and(Value::is_string)
        {
            continue;
        }
        for key in ["m.relates_to", "m.new_content", "m.mentions"] {
            new.remove(key);
        }

        let name = room
            .members
            .get(sender)
            .cloned()
            .flatten()
            .unwrap_or_else(|| sender.to_owned());
        let ts = event["origin_server_ts"].as_i64();
        let time = ts
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map(|t| {
                t.to_zoned_datetime(tz.clone())
                    .strftime("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_else(|| "?".to_owned());
        decorate(&mut new, &name, &time);

        plan.messages.push(Message {
            source_id: source_id.to_owned(),
            sender: sender.to_owned(),
            origin_server_ts: ts,
            content: new,
            relates_to: content.get("m.relates_to").cloned(),
        });
    }
    plan
}

/// Put sender and time in front of a message, as text and HTML. An emote
/// becomes text (it would show the importing account as its actor); a
/// file keeps its name in `filename` and gets them as caption.
fn decorate(content: &mut Map<String, Value>, name: &str, time: &str) {
    let text = |key: &str| {
        content
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let msgtype = text("msgtype").unwrap_or_default();
    let body = text("body").unwrap_or_default();
    let html = match (text("format"), text("formatted_body")) {
        (Some(format), Some(html)) if format == HTML => html,
        _ => plain_to_html(&body),
    };
    let html_name = format!("<b>{}</b>", escape_html(name));

    let (body, html) = if MEDIA_TYPES.contains(&msgtype.as_str()) {
        // Since Matrix 1.10 the body is a caption if a different filename is
        // set, and the file name otherwise.
        let filename = text("filename");
        let caption = filename.as_ref().is_some_and(|f| *f != body);
        content.insert(
            "filename".into(),
            filename.unwrap_or_else(|| body.clone()).into(),
        );
        if caption {
            (
                format!("[{time}] {name}: {body}"),
                format!("[{time}] {html_name}: {html}"),
            )
        } else {
            (format!("[{time}] {name}"), format!("[{time}] {html_name}"))
        }
    } else if msgtype == "m.emote" {
        content.insert("msgtype".into(), "m.text".into());
        (
            format!("[{time}] * {name} {body}"),
            format!("[{time}] * {html_name} {html}"),
        )
    } else {
        (
            format!("[{time}] {name}: {body}"),
            format!("[{time}] {html_name}: {html}"),
        )
    };
    content.insert("body".into(), body.into());
    content.insert("format".into(), HTML.into());
    content.insert("formatted_body".into(), html.into());
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn plain_to_html(text: &str) -> String {
    escape_html(text).replace('\n', "<br>")
}

/// The relation with the archive's event IDs replaced by the imported
/// ones; none if it points at a message that was not imported.
/// A reply to such a message stays a plain message; a thread message stays
/// in its thread, only without the reply.
fn remap(relation: &Value, posted: &HashMap<String, String>) -> Option<Value> {
    let mut relation = relation.as_object()?.clone();
    if let Some(id) = relation.get_mut("event_id") {
        *id = posted.get(id.as_str()?)?.clone().into();
    }
    if let Some(reply) = relation.get_mut("m.in_reply_to") {
        match reply["event_id"].as_str().and_then(|id| posted.get(id)) {
            Some(id) => reply["event_id"] = id.clone().into(),
            None => {
                relation.remove("m.in_reply_to");
                if relation.contains_key("is_falling_back") {
                    relation.insert("is_falling_back".into(), true.into());
                }
            }
        }
    }
    (!relation.is_empty()).then_some(Value::Object(relation))
}

/// One line of the progress file.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    /// The first line: where the messages go.
    Target {
        target_room_id: OwnedRoomId,
        /// Tells this import from a restarted one, see `post`.
        run: String,
    },
    /// A posted message: its event IDs in the archive and in the target.
    Posted { source: String, target: String },
}

/// The progress of importing one archived room, in the importing profile:
/// a JSON line with the target room, then one per posted message.
struct Progress {
    path: PathBuf,
    target: Option<OwnedRoomId>,
    run: String,
    /// Archive event ID to the imported one.
    posted: HashMap<String, String>,
}

impl Progress {
    fn load(client: &Client, room_id: &RoomId) -> anyhow::Result<Self> {
        let user = client.user_id().context("not logged in")?;
        let path = client.profile().state_file(
            Path::new(user.as_str())
                .join("import")
                .join(format!("{room_id}.jsonl")),
        )?;
        let mut progress = Self {
            path,
            target: None,
            run: String::new(),
            posted: HashMap::new(),
        };
        let raw = match fs::read_to_string(&progress.path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(progress),
            Err(e) => return Err(e).context(format!("read {}", progress.path.display())),
        };
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str(line) {
                Ok(Line::Target {
                    target_room_id,
                    run,
                }) => {
                    progress.target = Some(target_room_id);
                    progress.run = run;
                }
                Ok(Line::Posted { source, target }) => {
                    progress.posted.insert(source, target);
                }
                // A line cut off by a crash; the transaction ID keeps its
                // message from being posted twice.
                Err(_) => {}
            }
        }
        Ok(progress)
    }

    /// Start over: forget the target and what was posted, also on disk
    /// unless `dry_run`.
    fn forget(&mut self, dry_run: bool) -> anyhow::Result<()> {
        self.target = None;
        self.run.clear();
        self.posted.clear();
        if !dry_run {
            match fs::remove_file(&self.path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context(format!("remove {}", self.path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn set_target(&mut self, room_id: &RoomId) -> anyhow::Result<()> {
        self.target = Some(room_id.to_owned());
        self.run = random_passphrase()[..8].to_owned();
        let line = Line::Target {
            target_room_id: room_id.to_owned(),
            run: self.run.clone(),
        };
        crate::client::session::write_private(
            &self.path,
            format!("{}\n", serde_json::to_string(&line)?).as_bytes(),
        )
        .with_context(|| format!("write {}", self.path.display()))
    }

    fn record(&mut self, source: &str, target: &OwnedEventId) -> anyhow::Result<()> {
        let line = Line::Posted {
            source: source.to_owned(),
            target: target.to_string(),
        };
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .with_context(|| format!("open {}", self.path.display()))?;
        writeln!(file, "{}", serde_json::to_string(&line)?)?;
        self.posted.insert(source.to_owned(), target.to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use jiff::tz::TimeZone;
    use matrix_sdk::ruma::owned_room_id;
    use serde_json::{Value, json};

    use super::{ArchivedRoom, plan, remap};

    fn room(events: Vec<Value>) -> ArchivedRoom {
        ArchivedRoom {
            room_id: owned_room_id!("!old:example.org"),
            name: Some("Ops".into()),
            display_name: "Ops".into(),
            topic: None,
            is_direct: false,
            is_encrypted: true,
            members: BTreeMap::from([("@bob:example.org".to_owned(), Some("Bob".to_owned()))]),
            complete: true,
            events,
        }
    }

    /// An event at 2024-05-01 14:03 UTC.
    fn event(id: &str, sender: &str, kind: &str, content: Value) -> Value {
        json!({
            "event_id": id,
            "sender": sender,
            "type": kind,
            "origin_server_ts": 1_714_572_180_000_i64,
            "content": content,
        })
    }

    fn text(id: &str, sender: &str, body: &str) -> Value {
        event(
            id,
            sender,
            "m.room.message",
            json!({"msgtype": "m.text", "body": body}),
        )
    }

    #[test]
    fn sender_and_time_go_in_front() {
        let plan = plan(
            &room(vec![
                text("$1", "@bob:example.org", "a <b>\nc"),
                text("$2", "@carol:example.org", "hi"),
            ]),
            &TimeZone::UTC,
        );
        let first = &plan.messages[0].content;
        assert_eq!(first["body"], "[2024-05-01 14:03] Bob: a <b>\nc");
        assert_eq!(
            first["formatted_body"],
            "[2024-05-01 14:03] <b>Bob</b>: a &lt;b&gt;<br>c"
        );
        assert_eq!(first["format"], "org.matrix.custom.html");
        // Without a display name, the user ID.
        assert_eq!(
            plan.messages[1].content["body"],
            "[2024-05-01 14:03] @carol:example.org: hi"
        );
    }

    #[test]
    fn edits_are_applied_and_not_posted_themselves() {
        let edit = |id, sender| {
            event(
                id,
                sender,
                "m.room.message",
                json!({
                    "msgtype": "m.text",
                    "body": "* fixed",
                    "m.new_content": {"msgtype": "m.text", "body": format!("fixed by {sender}")},
                    "m.relates_to": {"rel_type": "m.replace", "event_id": "$1"},
                }),
            )
        };
        let plan = plan(
            &room(vec![
                text("$1", "@bob:example.org", "typo"),
                edit("$2", "@bob:example.org"),
                // Only the sender may edit.
                edit("$3", "@mallory:example.org"),
            ]),
            &TimeZone::UTC,
        );
        assert_eq!(plan.messages.len(), 1);
        assert_eq!(
            plan.messages[0].content["body"],
            "[2024-05-01 14:03] Bob: fixed by @bob:example.org"
        );
    }

    #[test]
    fn a_redacted_message_stays_out_despite_its_edit() {
        let plan = plan(
            &room(vec![
                event("$1", "@bob:example.org", "m.room.message", json!({})),
                event(
                    "$2",
                    "@bob:example.org",
                    "m.room.message",
                    json!({
                        "msgtype": "m.text",
                        "body": "* secret",
                        "m.new_content": {"msgtype": "m.text", "body": "secret"},
                        "m.relates_to": {"rel_type": "m.replace", "event_id": "$1"},
                    }),
                ),
            ]),
            &TimeZone::UTC,
        );
        assert!(plan.messages.is_empty());
    }

    #[test]
    fn only_messages_are_imported() {
        let plan = plan(
            &room(vec![
                event(
                    "$1",
                    "@bob:example.org",
                    "m.room.member",
                    json!({"membership": "join"}),
                ),
                event("$2", "@bob:example.org", "m.reaction", json!({})),
                // Redacted.
                event("$3", "@bob:example.org", "m.room.message", json!({})),
                event(
                    "$4",
                    "@bob:example.org",
                    "m.room.encrypted",
                    json!({"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "x"}),
                ),
                text("$5", "@bob:example.org", "kept"),
            ]),
            &TimeZone::UTC,
        );
        assert_eq!(plan.undecryptable, 1);
        assert_eq!(plan.messages.len(), 1);
        assert_eq!(plan.messages[0].source_id, "$5");
    }

    #[test]
    fn emotes_become_text_and_files_get_a_caption() {
        let plan = plan(
            &room(vec![
                event(
                    "$1",
                    "@bob:example.org",
                    "m.room.message",
                    json!({"msgtype": "m.emote", "body": "waves"}),
                ),
                event(
                    "$2",
                    "@bob:example.org",
                    "m.room.message",
                    json!({"msgtype": "m.image", "body": "cat.png", "url": "mxc://a/b"}),
                ),
                event(
                    "$3",
                    "@bob:example.org",
                    "m.room.message",
                    json!({"msgtype": "m.file", "body": "see", "filename": "x.pdf", "url": "mxc://a/c"}),
                ),
            ]),
            &TimeZone::UTC,
        );
        let [emote, image, file] = &plan.messages[..] else {
            panic!("three messages expected");
        };
        assert_eq!(emote.content["msgtype"], "m.text");
        assert_eq!(emote.content["body"], "[2024-05-01 14:03] * Bob waves");
        assert_eq!(image.content["filename"], "cat.png");
        assert_eq!(image.content["body"], "[2024-05-01 14:03] Bob");
        assert_eq!(image.content["url"], "mxc://a/b");
        assert_eq!(file.content["filename"], "x.pdf");
        assert_eq!(file.content["body"], "[2024-05-01 14:03] Bob: see");
    }

    #[test]
    fn relations_point_at_the_imported_messages() {
        let posted = HashMap::from([
            ("$root".to_owned(), "$new-root".to_owned()),
            ("$reply".to_owned(), "$new-reply".to_owned()),
        ]);
        let thread = json!({
            "rel_type": "m.thread",
            "event_id": "$root",
            "is_falling_back": true,
            "m.in_reply_to": {"event_id": "$reply"},
        });
        assert_eq!(
            remap(&thread, &posted),
            Some(json!({
                "rel_type": "m.thread",
                "event_id": "$new-root",
                "is_falling_back": true,
                "m.in_reply_to": {"event_id": "$new-reply"},
            }))
        );
        // A reply to a message that was not imported loses the relation.
        assert_eq!(
            remap(&json!({"m.in_reply_to": {"event_id": "$gone"}}), &posted),
            None
        );
        // In a thread, it stays in the thread.
        let thread_reply = json!({
            "rel_type": "m.thread",
            "event_id": "$root",
            "is_falling_back": false,
            "m.in_reply_to": {"event_id": "$gone"},
        });
        assert_eq!(
            remap(&thread_reply, &posted),
            Some(json!({"rel_type": "m.thread", "event_id": "$new-root", "is_falling_back": true}))
        );
        // Without its root, the thread is gone.
        assert_eq!(
            remap(
                &json!({"rel_type": "m.thread", "event_id": "$gone"}),
                &posted
            ),
            None
        );
    }
}
