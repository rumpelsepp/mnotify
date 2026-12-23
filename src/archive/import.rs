//! `mn import`: post the messages of an `Archive` into rooms, as the
//! importing account. Each message gets its original sender and time in
//! front; replies and threads point at the imported messages, edits are
//! applied to the message they edit, files are uploaded again.
//!
//! Resumable: the messages posted so far are kept per archived room in a
//! file in the importing profile, and a run continues after the last one.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use jiff::tz::TimeZone;
use matrix_sdk::config::RequestConfig;
use matrix_sdk::ruma::api::error::{ErrorKind, RetryAfter};
use matrix_sdk::ruma::events::direct::DirectEventContent;
use matrix_sdk::ruma::events::room::avatar::ImageInfo as AvatarInfo;
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::{ImageInfo, MediaSource, ThumbnailInfo};
use matrix_sdk::ruma::exports::http::StatusCode;
use matrix_sdk::ruma::time::SystemTime;
use matrix_sdk::ruma::{
    OwnedEventId, OwnedRoomId, OwnedTransactionId, OwnedUserId, RoomId, UserId,
};
use matrix_sdk::{HttpError, Room, RoomState};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tracing::{info, warn};

use super::{Archive, ArchivedRoom, KeyFile, MEDIA_TYPES, content_media, random_passphrase};
use crate::client::room::attachment_config;
use crate::client::{Client, NewRoom};
use crate::output::{self, Output};
use crate::terminal;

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
    /// Make the new room a direct chat with this user.
    pub(crate) direct: Option<OwnedUserId>,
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
    /// Whether the archive has the whole history of the room, and the export
    /// got its keys and members, too.
    archive_complete: bool,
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

/// An archived room picked by its name (`mn import <file> <name>`) and the
/// room of this account it goes into.
pub(crate) struct Pick {
    pub(crate) room_id: OwnedRoomId,
    /// None: a new room.
    pub(crate) target: Option<Room>,
    /// Both rooms with their latest messages, for the user to check.
    pub(crate) summary: String,
}

/// Messages shown per room in `Pick::summary`.
const SAMPLES: usize = 2;

/// Find the archived room named `name` (or with that room ID) and, unless
/// `into` is given, the room of this account to import it into: the one of
/// an earlier import (unless `restart`), else the joined room of that name
/// (unless a `direct` chat is to be created), else a new one.
pub(crate) async fn pick(
    client: &Client,
    archive: &Archive,
    name: &str,
    into: Option<Room>,
    direct: Option<&UserId>,
    restart: bool,
) -> anyhow::Result<Pick> {
    anyhow::ensure!(!name.trim().is_empty(), "the room name is empty");
    let archived: Vec<(&ArchivedRoom, Vec<String>)> = archive
        .rooms
        .iter()
        .map(|r| {
            let names = [Some(r.display_name.clone()), r.name.clone()]
                .into_iter()
                .flatten()
                .chain(
                    std::iter::once(&r.room_id)
                        .chain(&r.predecessors)
                        .map(ToString::to_string),
                )
                .collect();
            (r, names)
        })
        .collect();
    let room = match matching(&archived, name).as_slice() {
        [room] => **room,
        [] => bail!(
            "no room named {name:?} in the archive; it has: {}",
            listing(
                archive
                    .rooms
                    .iter()
                    .map(|r| (r.display_name.clone(), &*r.room_id))
            )
        ),
        many => bail!(
            "{} rooms in the archive are named like {name:?}: {}; give the room ID instead of \
             the name",
            many.len(),
            listing(many.iter().map(|r| (r.display_name.clone(), &*r.room_id)))
        ),
    };

    let earlier = if restart {
        None
    } else {
        Progress::load(client, room)?.target
    };
    let mut note = "";
    let target = match (into, earlier) {
        (Some(into), Some(earlier)) if into.room_id() != earlier => {
            bail!("already imported into {earlier}; pass --restart to start over in another room")
        }
        (Some(into), earlier) => {
            if earlier.is_some() {
                note = " (where an earlier run imported it)";
            }
            Some(into)
        }
        (None, Some(earlier)) => {
            note = " (where an earlier run imported it)";
            Some(
                client
                    .get_room(&earlier)
                    .filter(|r| r.state() == RoomState::Joined)
                    .with_context(|| {
                        format!(
                            "not in {earlier}, the room of an earlier import; pass --restart to \
                             start over"
                        )
                    })?,
            )
        }
        (None, None) if direct.is_some() => None,
        (None, None) => {
            let mut joined = Vec::new();
            for r in client.joined_rooms() {
                // The archived room itself, when importing into the same account.
                if r.room_id() == room.room_id {
                    continue;
                }
                let names = [Some(r.display_name().await?.to_string()), r.name()]
                    .into_iter()
                    .flatten()
                    .collect();
                joined.push((r, names));
            }
            match matching(&joined, name).as_slice() {
                [] => None,
                [target] => Some((*target).clone()),
                many => {
                    let mut rooms = Vec::new();
                    for r in many {
                        rooms.push((r.display_name().await?.to_string(), r.room_id()));
                    }
                    bail!(
                        "{} of your rooms are named like {name:?}: {}; pick one with --into",
                        many.len(),
                        listing(rooms.into_iter())
                    )
                }
            }
        }
    };
    // Both checked by the import, too, but better before asking.
    if let (Some(target), Some(user)) = (&target, direct) {
        ensure_direct(target, user).await?;
    }
    if let Some(target) = &target
        && room.was_encrypted()
        && !target.latest_encryption_state().await?.is_encrypted()
    {
        bail!(
            "{} is not encrypted, but the archived room was; pick an encrypted one with --into",
            target.room_id()
        );
    }

    let mut summary = format!(
        "from the archive: {} ({}), {} events\n",
        room.display_name,
        room.room_id,
        room.events.len()
    );
    if let Some(why) = incomplete(room) {
        summary.push_str(&format!("warning: {why}\n"));
    }
    if note.is_empty()
        && let Some(why) = loses_direct(room, target.as_ref(), direct).await?
    {
        summary.push_str(&format!("warning: {why}\n"));
    }
    for event in samples(&room.events) {
        let raw = serde_json::value::to_raw_value(event)?;
        summary.push_str(&format!("    {}\n", output::event_line(&raw, false)));
    }
    match &target {
        None if let Some(user) = direct => {
            summary.push_str(&format!(
                "into a new direct chat with {user}, who is invited\n"
            ));
        }
        None => summary.push_str(&format!("into a new room: {}\n", room.display_name)),
        Some(target) => {
            summary.push_str(&format!(
                "into: {} ({}){note}\n",
                target.display_name().await?,
                target.room_id()
            ));
            let events: Vec<Value> = client
                .messages(target, 20)
                .await?
                .iter()
                .filter_map(|e| serde_json::from_str(e.raw().json().get()).ok())
                .collect();
            let samples = samples(&events);
            if samples.is_empty() {
                summary.push_str("    (no recent messages)\n");
            } else if note.is_empty() {
                summary.push_str(
                    "warning: the room is not empty; the imported messages come after the ones \
                     in it\n",
                );
            }
            for event in samples {
                let raw = serde_json::value::to_raw_value(event)?;
                summary.push_str(&format!("    {}\n", output::event_line(&raw, false)));
            }
        }
    }
    Ok(Pick {
        room_id: room.room_id.clone(),
        target,
        summary,
    })
}

/// The latest `SAMPLES` messages of `events` (oldest first), without edits
/// and deleted ones.
fn samples(events: &[Value]) -> Vec<&Value> {
    let mut samples: Vec<&Value> = events
        .iter()
        .rev()
        .filter(|e| {
            e["type"] == "m.room.message"
                && e["content"]["body"].is_string()
                && e["content"]["m.relates_to"]["rel_type"] != "m.replace"
        })
        .take(SAMPLES)
        .collect();
    samples.reverse();
    samples
}

/// The items one of whose names is `name`, ignoring case; if there are
/// none, those with a name containing it.
fn matching<'a, T>(items: &'a [(T, Vec<String>)], name: &str) -> Vec<&'a T> {
    let name = name.to_lowercase();
    let names = |item: &(T, Vec<String>)| -> Vec<String> {
        item.1.iter().map(|n| n.to_lowercase()).collect()
    };
    let exact: Vec<&T> = items
        .iter()
        .filter(|item| names(item).contains(&name))
        .map(|(t, _)| t)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    items
        .iter()
        .filter(|item| names(item).iter().any(|n| n.contains(&name)))
        .map(|(t, _)| t)
        .collect()
}

/// `name (room ID), …` for an error message.
fn listing<'a>(rooms: impl Iterator<Item = (String, &'a RoomId)>) -> String {
    rooms
        .map(|(name, id)| format!("{name} ({id})"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The rooms of `archive` with these IDs, also by that of a room they were
/// upgraded from; all if there are none.
fn select<'a>(archive: &'a Archive, ids: &[OwnedRoomId]) -> anyhow::Result<Vec<&'a ArchivedRoom>> {
    if ids.is_empty() {
        return Ok(archive.rooms.iter().collect());
    }
    ids.iter()
        .map(|id| {
            archive
                .rooms
                .iter()
                .find(|r| r.room_id == *id || r.predecessors.contains(id))
                .with_context(|| format!("{id} is not in the archive"))
        })
        .collect()
}

/// What `archive` lacks of `room`, if anything.
fn incomplete(room: &ArchivedRoom) -> Option<String> {
    let errors = room.errors.join("; ");
    match (room.complete, errors.is_empty()) {
        (true, true) => None,
        (false, true) => Some("the archive does not have its whole history".to_owned()),
        (true, false) => Some(format!("the export of this room was incomplete: {errors}")),
        (false, false) => Some(format!(
            "the archive does not have its whole history: {errors}"
        )),
    }
}

/// Why the archived direct chat `room` would be none after the import into
/// `target` (None: a new room), if so.
async fn loses_direct(
    room: &ArchivedRoom,
    target: Option<&Room>,
    direct: Option<&UserId>,
) -> anyhow::Result<Option<String>> {
    if !room.is_direct || direct.is_some() {
        return Ok(None);
    }
    Ok(match target {
        None => Some(
            "this is a direct chat, but the new room will be a normal one with only you in it; \
             pass --direct <USER_ID> to make it one, or --into <ROOM> for one you have"
                .to_owned(),
        ),
        Some(target) if !target.is_direct().await? => Some(format!(
            "this is a direct chat, but {} is not",
            target.room_id()
        )),
        Some(_) => None,
    })
}

/// `--direct` only makes a new room a direct chat; the one of an earlier
/// import has to be with `user` already, if only `mark_direct` failed.
async fn ensure_direct(target: &Room, user: &UserId) -> anyhow::Result<()> {
    let targets = target.direct_targets();
    if targets.iter().any(|t| *t == user) {
        return Ok(());
    }
    if targets.is_empty()
        && target.active_members_count() <= 2
        && let Some(member) = target.get_member(user).await?
        && matches!(
            member.membership(),
            MembershipState::Join | MembershipState::Invite
        )
    {
        return Ok(());
    }
    bail!(
        "already imported into {}, which is no direct chat with {user}; go on there without \
         --direct, or pass --restart to start over in a new one",
        target.room_id()
    );
}

/// Add `target` to the account's direct chats with `user` unless it is one:
/// when creating a room, the SDK only logs if that fails.
async fn mark_direct(client: &Client, target: &Room, user: &OwnedUserId) -> anyhow::Result<()> {
    let direct = client
        .account()
        .fetch_account_data_static::<DirectEventContent>()
        .await?
        .map(|raw| raw.deserialize())
        .transpose()?
        .unwrap_or_default();
    let marked = direct
        .iter()
        .any(|(u, rooms)| *u == *user && rooms.iter().any(|r| r == target.room_id()));
    if !marked {
        client
            .account()
            .mark_as_dm(target.room_id(), std::slice::from_ref(user))
            .await?;
    }
    Ok(())
}

/// Warn about the rooms to import that are not complete in `archive`, and
/// about direct chats that would become normal rooms; for a room picked by
/// name, `Pick::summary` does.
pub(crate) async fn warn_before(
    client: &Client,
    archive: &Archive,
    opts: &Options,
) -> anyhow::Result<()> {
    for room in select(archive, &opts.rooms)? {
        let mut warnings = Vec::from_iter(incomplete(room));
        // Where an earlier run started, it is too late.
        if opts.restart || Progress::load(client, room)?.target.is_none() {
            warnings.extend(loses_direct(room, opts.into.as_ref(), opts.direct.as_deref()).await?);
        }
        for why in warnings {
            eprintln!("warning: {} ({}): {why}", room.display_name, room.room_id);
        }
    }
    Ok(())
}

pub(crate) async fn import(
    client: &Client,
    mut archive: Archive,
    opts: &Options,
) -> anyhow::Result<Report> {
    let room_keys = std::mem::take(&mut archive.room_keys);
    let rooms = select(&archive, &opts.rooms)?;
    if opts.into.is_some() && rooms.len() != 1 {
        bail!(
            "--into takes the messages of one room, the archive has {}; pick it with --room",
            rooms.len()
        );
    }

    if opts.direct.is_some() && rooms.len() != 1 {
        bail!(
            "--direct takes the messages of one room, the archive has {}; pick it with --room",
            rooms.len()
        );
    }

    let room_keys = if opts.keys && !opts.dry_run {
        let ids: HashSet<&RoomId> = rooms
            .iter()
            .flat_map(|r| std::iter::once(&r.room_id).chain(&r.predecessors))
            .map(|id| &**id)
            .collect();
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
    let total = rooms.len();
    terminal::progress(format_args!(
        "{} {total} rooms",
        if opts.dry_run {
            "Checking"
        } else {
            "Importing"
        }
    ));
    for (i, room) in rooms.into_iter().enumerate() {
        terminal::progress(format_args!("[{}/{total}] {}", i + 1, room.display_name));
        let plan = plan(room, &tz);
        let mut report = RoomReport {
            room_id: room.room_id.clone(),
            name: room.display_name.clone(),
            target_room_id: None,
            messages: 0,
            posted_before: 0,
            posted: 0,
            undecryptable: plan.undecryptable,
            archive_complete: incomplete(room).is_none(),
            error: None,
        };
        let result = import_room(client, &archive, room, plan.messages, opts, &mut report).await;
        report.error = result.err().map(|e| format!("{e:#}"));
        match &report.error {
            Some(e) => terminal::progress(format_args!("    failed: {e}")),
            None if opts.dry_run => terminal::progress(format_args!(
                "    {} messages, {} posted before",
                report.messages, report.posted_before
            )),
            None => terminal::progress(format_args!(
                "    {} messages posted, {} before",
                report.posted, report.posted_before
            )),
        }
        reports.push(report);
    }
    Ok(Report {
        room_keys,
        rooms: reports,
    })
}

/// Posted messages between two progress lines.
const PROGRESS_EVERY: usize = 100;

/// How long to wait when the homeserver rate-limits without saying how long.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);

/// How long to retry a request that keeps failing for another transient reason
/// (network, server error), as long as the SDK would: a homeserver may be down
/// for an upgrade.
const PATIENCE: Duration = Duration::from_secs(15 * 60);

/// Longest wait between two of these retries.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

async fn import_room(
    client: &Client,
    archive: &Archive,
    room: &ArchivedRoom,
    mut messages: Vec<Message>,
    opts: &Options,
    report: &mut RoomReport,
) -> anyhow::Result<()> {
    let mut progress = Progress::load(client, room)?;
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
        && room.was_encrypted()
        && !target.latest_encryption_state().await?.is_encrypted()
    {
        bail!(
            "{} is not encrypted, but the archived room was; the messages (and the keys \
             of its files) would be readable by the server",
            target.room_id()
        );
    }
    if let (Some(target), Some(user)) = (&target, &opts.direct) {
        ensure_direct(target, user).await?;
    }
    if opts.dry_run {
        return Ok(());
    }

    let mut limiter = RateLimitNotice::default();
    let target = match target {
        Some(target) => target,
        // Only a rate limit is retried: after other errors the room may
        // have been created after all.
        None => {
            let target = persist(&mut limiter, Duration::ZERO, || {
                client.create_room(NewRoom {
                    // Without a name, a direct chat is named after the other
                    // person, for both.
                    name: room
                        .name
                        .clone()
                        .or_else(|| opts.direct.is_none().then(|| room.display_name.clone())),
                    topic: room.topic.clone(),
                    alias: None,
                    // Right away, so that the other person gets the keys of
                    // the messages.
                    invite: opts.direct.iter().cloned().collect(),
                    direct: opts.direct.is_some(),
                    public: false,
                    encrypted: room.was_encrypted(),
                })
            })
            .await?;
            if let Some(avatar) = &room.avatar {
                set_avatar(&target, archive, avatar).await;
            }
            target
        }
    };
    if progress.target.is_none() {
        progress.set_target(target.room_id())?;
    }
    report.target_room_id = Some(target.room_id().to_owned());
    if let Some(user) = &opts.direct {
        mark_direct(client, &target, user)
            .await
            .with_context(|| format!("cannot make {} a direct chat", target.room_id()))?;
    }

    for message in &messages[start..] {
        let event_id = post(&target, archive, room, message, &progress, &mut limiter)
            .await
            .with_context(|| format!("cannot post {}", message.source_id))?;
        progress.record(&message.source_id, &event_id)?;
        report.posted += 1;
        if report.posted.is_multiple_of(PROGRESS_EVERY) {
            terminal::progress(format_args!(
                "    {}/{} messages",
                start + report.posted,
                report.messages
            ));
        }
    }
    info!(
        "{}: {} messages posted into {}",
        room.room_id,
        report.posted,
        target.room_id()
    );
    Ok(())
}

/// Give a new room the avatar of the archived one: uploaded again if the
/// archive has its file, else linked to the original. A failure only costs
/// the avatar.
async fn set_avatar(target: &Room, archive: &Archive, avatar: &Value) {
    let Some(uri) = avatar["url"].as_str() else {
        return;
    };
    let mut info: Option<AvatarInfo> = serde_json::from_value(avatar["info"].clone()).ok();
    let result = match archive.media.get(uri) {
        Some(data) => {
            // The thumbnail stays on the old server; better none than that.
            if let Some(info) = &mut info {
                info.thumbnail_url = None;
                info.thumbnail_info = None;
            }
            let mime = info
                .as_ref()
                .and_then(|i| i.mimetype.as_deref())
                .and_then(|m| m.parse().ok())
                .unwrap_or(mime::APPLICATION_OCTET_STREAM);
            target.upload_avatar(&mime, data.clone(), info).await
        }
        None => target.set_avatar_url(uri.into(), info).await,
    };
    if let Err(e) = result {
        warn!("cannot set the avatar of {}: {e}", target.room_id());
    }
}

/// Post one message; a file is uploaded again if the archive has it. Uploads
/// and the post are retried by `persist`, not by the SDK, which waits silently.
async fn post(
    target: &Room,
    archive: &Archive,
    room: &ArchivedRoom,
    message: &Message,
    progress: &Progress,
    limiter: &mut RateLimitNotice,
) -> anyhow::Result<OwnedEventId> {
    let mut content = message.content.clone();
    let file = MEDIA_TYPES
        .contains(&content["msgtype"].as_str().unwrap_or_default())
        .then(|| content_media(&Value::Object(content.clone())))
        .flatten()
        .and_then(|(uri, _)| archive.media.get(&uri));
    if let Some(data) = file {
        upload_file(target, &mut content, data, limiter).await?;
    }

    if let Some(relation) = message
        .relates_to
        .as_ref()
        .and_then(|r| remap(r, &progress.posted))
    {
        content.insert("m.relates_to".into(), relation);
    }
    content.insert(
        ORIGIN_KEY.into(),
        json!({
            "room_id": message.room_id.as_deref().unwrap_or(room.room_id.as_str()),
            "event_id": message.source_id,
            "sender": message.sender,
            "origin_server_ts": message.origin_server_ts,
        }),
    );
    // Nobody is notified: the names in front would match the legacy push
    // rules that look for display names in the body.
    content.insert("m.mentions".into(), json!({}));

    // The same transaction ID for the same message within an import: if a
    // post is repeated soon after its answer got lost, the server does not
    // post it twice (Synapse remembers them for a while, per login). A
    // restarted import has a new `run` and really posts again.
    let txn_id =
        OwnedTransactionId::from(format!("mn-import-{}-{}", progress.run, message.source_id));
    let response = persist(limiter, PATIENCE, || {
        target
            .send_raw("m.room.message", Value::Object(content.clone()))
            .with_transaction_id(&txn_id)
            .with_request_config(RequestConfig::new().disable_retry())
            .into_future()
    })
    .await?;
    Ok(response.response.event_id)
}

/// Upload the file of a message, for an image with a new thumbnail, and make
/// `content` refer to it.
async fn upload_file(
    target: &Room,
    content: &mut Map<String, Value>,
    data: &[u8],
    limiter: &mut RateLimitNotice,
) -> anyhow::Result<()> {
    let content_type = content
        .get("info")
        .and_then(|i| i["mimetype"].as_str())
        .and_then(|m| m.parse().ok())
        .unwrap_or_else(|| {
            let filename = content.get("filename").and_then(Value::as_str);
            mime_guess::from_path(filename.unwrap_or("file")).first_or_octet_stream()
        });
    let config = attachment_config(&content_type, data);
    let source = upload(target, &content_type, data, limiter).await?;
    let thumbnail = match config.thumbnail {
        Some(thumbnail) => {
            let (data, content_type, info) = thumbnail.into_parts();
            Some((upload(target, &content_type, &data, limiter).await?, info))
        }
        None => None,
    };
    let image = config.info.map(ImageInfo::from).unwrap_or_default();
    refer_to(
        content,
        &source,
        &content_type,
        data.len(),
        image,
        thumbnail,
    )
}

/// Upload `data`, encrypted if the room is.
async fn upload(
    target: &Room,
    content_type: &mime::Mime,
    data: &[u8],
    limiter: &mut RateLimitNotice,
) -> anyhow::Result<MediaSource> {
    let client = target.client();
    let config = RequestConfig::new().disable_retry();
    if target.latest_encryption_state().await?.is_encrypted() {
        let file = persist(limiter, PATIENCE, || async {
            client
                .upload_encrypted_file(&mut Cursor::new(data))
                .with_request_config(config)
                .await
        })
        .await?;
        return Ok(MediaSource::Encrypted(Box::new(file)));
    }
    // As the SDK does without a config: 1 Mbit/s, at least five minutes.
    let config = config.timeout(Duration::from_secs((data.len() as u64 / 125_000).max(300)));
    let response = persist(limiter, PATIENCE, || {
        client
            .media()
            .upload(content_type, data.to_vec(), Some(config))
            .into_future()
    })
    .await?;
    Ok(MediaSource::Plain(response.content_uri))
}

/// Replace the file `content` refers to. Its metadata (e.g. a duration) is
/// kept, except for what is known from the file itself and the thumbnail,
/// which is still on the old server. Fields beyond the common ones go: they
/// may refer to the old file, too (`org.matrix.msc1767.file`), or make it a
/// voice message, which clients may show without the caption.
fn refer_to(
    content: &mut Map<String, Value>,
    source: &MediaSource,
    content_type: &mime::Mime,
    size: usize,
    mut image: ImageInfo,
    thumbnail: Option<(MediaSource, Box<ThumbnailInfo>)>,
) -> anyhow::Result<()> {
    content.retain(|key, _| {
        matches!(
            key.as_str(),
            "msgtype" | "body" | "format" | "formatted_body" | "filename" | "info"
        )
    });
    match source {
        MediaSource::Plain(uri) => content.insert("url".into(), json!(uri)),
        MediaSource::Encrypted(file) => content.insert("file".into(), serde_json::to_value(file)?),
    };

    let mut info = match content.remove("info") {
        Some(Value::Object(info)) => info,
        _ => Map::new(),
    };
    for key in ["thumbnail_url", "thumbnail_file", "thumbnail_info"] {
        info.remove(key);
    }
    if let Some((source, thumbnail_info)) = thumbnail {
        image.thumbnail_source = Some(source);
        image.thumbnail_info = Some(thumbnail_info);
    }
    if let Value::Object(image) = serde_json::to_value(image)? {
        info.extend(image);
    }
    info.insert("mimetype".into(), content_type.as_ref().into());
    info.insert("size".into(), size.into());
    content.insert("info".into(), info.into());
    Ok(())
}

/// Why a request failed, as far as retrying it is concerned.
enum Failure {
    /// The homeserver rate-limits us, possibly saying for how long.
    RateLimited(Option<Duration>),
    /// Network trouble or a server error: may work on the next attempt.
    Transient,
    Permanent,
}

fn classify(error: &anyhow::Error) -> Failure {
    let http = error.chain().find_map(|cause| {
        cause
            .downcast_ref::<matrix_sdk::Error>()
            .and_then(|e| match e {
                matrix_sdk::Error::Http(http) => Some(&**http),
                _ => None,
            })
            .or_else(|| cause.downcast_ref::<HttpError>())
    });
    let Some(http) = http else {
        return Failure::Permanent;
    };
    if let Some(ErrorKind::LimitExceeded(data)) = http.client_api_error_kind() {
        return Failure::RateLimited(data.retry_after.as_ref().and_then(|r| match r {
            RetryAfter::Delay(delay) => Some(*delay),
            RetryAfter::DateTime(time) => time.duration_since(SystemTime::now()).ok(),
        }));
    }
    if matches!(http, HttpError::Reqwest(_)) {
        return Failure::Transient;
    }
    match http.as_client_api_error().map(|e| e.status_code) {
        // From a reverse proxy, which does not send a Matrix error.
        Some(StatusCode::TOO_MANY_REQUESTS) => Failure::RateLimited(None),
        Some(StatusCode::REQUEST_TIMEOUT) => Failure::Transient,
        Some(status) if status.is_server_error() => Failure::Transient,
        _ => Failure::Permanent,
    }
}

/// Says on the terminal that the homeserver rate-limits the import, but not
/// for every message: under a tight limit, nearly each one waits a little.
#[derive(Default)]
struct RateLimitNotice {
    last: Option<Instant>,
}

impl RateLimitNotice {
    /// Minimum time between two notices about short waits.
    const EVERY: Duration = Duration::from_secs(60);
    /// A wait at least this long is always announced.
    const LONG: Duration = Duration::from_secs(10);

    fn waiting(&mut self, wait: Duration) {
        info!("rate-limited, waiting {wait:?}");
        if wait >= Self::LONG || self.last.is_none_or(|last| last.elapsed() >= Self::EVERY) {
            terminal::progress(format_args!(
                "    rate-limited by the server, waiting {}s (it limits how fast an \
                 account may send)",
                wait.as_secs_f64().ceil()
            ));
            self.last = Some(Instant::now());
        }
    }
}

/// Run `request` until it succeeds: when rate-limited, as often as it takes,
/// after waiting as long as the server asks; after other transient failures
/// for as long as `patience`, waiting 2, 4, 8, ... seconds. Only for requests
/// that are safe to repeat.
async fn persist<T, E, F, Fut>(
    limiter: &mut RateLimitNotice,
    patience: Duration,
    mut request: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: Into<anyhow::Error>,
{
    let mut failures = 0;
    let mut failing_since = None;
    loop {
        let error = match request().await {
            Ok(value) => return Ok(value),
            Err(e) => e.into(),
        };
        let wait = match classify(&error) {
            Failure::RateLimited(wait) => {
                let wait = wait.unwrap_or(RATE_LIMIT_WAIT);
                limiter.waiting(wait);
                wait
            }
            Failure::Transient
                if failing_since.get_or_insert_with(Instant::now).elapsed() < patience =>
            {
                failures += 1;
                let wait = Duration::from_secs(2u64.saturating_pow(failures)).min(MAX_BACKOFF);
                warn!("{error:#}; retrying in {}s", wait.as_secs());
                wait
            }
            Failure::Transient | Failure::Permanent => return Err(error),
        };
        tokio::time::sleep(wait).await;
    }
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
    /// Its room, if not the archived room itself but one it was upgraded
    /// from; events from `/messages` carry it.
    room_id: Option<String>,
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
            room_id: event["room_id"].as_str().map(ToOwned::to_owned),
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
    /// The progress of `room`; if it was imported before it was upgraded, that
    /// of the room it replaced, which then goes on for the new one.
    fn load(client: &Client, room: &ArchivedRoom) -> anyhow::Result<Self> {
        let user = client.user_id().context("not logged in")?;
        let paths = std::iter::once(&room.room_id)
            .chain(&room.predecessors)
            .map(|id| {
                client.profile().state_file(
                    Path::new(user.as_str())
                        .join("import")
                        .join(format!("{id}.jsonl")),
                )
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        let path = paths
            .iter()
            .find(|p| p.exists())
            .unwrap_or(&paths[0])
            .clone();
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

    use super::{
        ArchivedRoom, Failure, ImageInfo, MediaSource, ThumbnailInfo, classify, matching, plan,
        refer_to, remap,
    };

    fn room(events: Vec<Value>) -> ArchivedRoom {
        ArchivedRoom {
            room_id: owned_room_id!("!old:example.org"),
            name: Some("Ops".into()),
            display_name: "Ops".into(),
            topic: None,
            is_direct: false,
            is_encrypted: true,
            members: BTreeMap::from([("@bob:example.org".to_owned(), Some("Bob".to_owned()))]),
            avatar: None,
            predecessors: Vec::new(),
            complete: true,
            errors: Vec::new(),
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
    fn samples_skip_edits_and_deleted_messages() {
        let message = |body: &str| json!({"type": "m.room.message", "content": {"body": body}});
        let events = vec![
            message("one"),
            message("two"),
            json!({"type": "m.room.message", "content": {"body": "* two",
                "m.relates_to": {"rel_type": "m.replace", "event_id": "$x"}}}),
            json!({"type": "m.room.message", "content": {}}),
            json!({"type": "m.reaction", "content": {}}),
        ];
        assert_eq!(super::samples(&events), [&events[0], &events[1]]);
    }

    #[test]
    fn an_encrypted_predecessor_counts() {
        let mut room = room(vec![text("$1", "@bob:example.org", "hi")]);
        room.is_encrypted = false;
        assert!(!room.was_encrypted());
        let mut encryption = event("$2", "@bob:example.org", "m.room.encryption", json!({}));
        encryption["state_key"] = json!("");
        room.events.push(encryption);
        assert!(room.was_encrypted());
    }

    #[test]
    fn matching_prefers_whole_names() {
        let items = vec![
            ("a", vec!["Stefan Tatschner".to_owned()]),
            (
                "b",
                vec!["Stefan Tatschner (work)".to_owned(), "Work".to_owned()],
            ),
            ("c", vec!["Ops".to_owned()]),
        ];
        assert_eq!(matching(&items, "stefan tatschner"), [&"a"]);
        assert_eq!(matching(&items, "Stefan"), [&"a", &"b"]);
        assert_eq!(matching(&items, "work"), [&"b"]);
        assert!(matching(&items, "Bob").is_empty());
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

    #[test]
    fn an_uploaded_file_replaces_the_old_one() {
        let mut content = json!({
            "msgtype": "m.video", "body": "cap", "filename": "v.mp4", "url": "mxc://old/v",
            "org.matrix.msc1767.file": {"url": "mxc://old/v"},
            "info": {
                "duration": 1200, "w": 40, "size": 1,
                "thumbnail_url": "mxc://old/t", "thumbnail_info": {"w": 4},
            },
        })
        .as_object()
        .unwrap()
        .clone();
        let source = MediaSource::Plain("mxc://new/v".into());
        refer_to(
            &mut content,
            &source,
            &"video/mp4".parse().unwrap(),
            9,
            ImageInfo::new(),
            None,
        )
        .unwrap();
        assert_eq!(
            Value::Object(content.clone()),
            json!({
                "msgtype": "m.video", "body": "cap", "filename": "v.mp4", "url": "mxc://new/v",
                "info": {"duration": 1200, "w": 40, "size": 9, "mimetype": "video/mp4"},
            })
        );

        let mut image = ImageInfo::new();
        image.width = Some(1600u32.into());
        refer_to(
            &mut content,
            &source,
            &mime::IMAGE_PNG,
            9,
            image,
            Some((
                MediaSource::Plain("mxc://new/t".into()),
                Box::new(ThumbnailInfo::new()),
            )),
        )
        .unwrap();
        assert_eq!(content["info"]["w"], 1600);
        assert_eq!(content["info"]["thumbnail_url"], "mxc://new/t");

        let encrypted = |url: &str| -> MediaSource {
            serde_json::from_value(json!({"file": {
                "url": url, "v": "v2", "iv": "w+sE15fzSc0AAAAAAAAAAA",
                "key": {"kty": "oct", "key_ops": ["encrypt", "decrypt"], "alg": "A256CTR",
                    "k": "aWF6-32KGYaC3A_FEUCk1Bt0JA37zP0wrStgmdCaW-0", "ext": true},
                "hashes": {"sha256": "fdSLu/YkRx3Wyh3KQabP3rd6+SFiKg5lsJZQHtkSAYA"},
            }}))
            .unwrap()
        };
        let thumbnail = (encrypted("mxc://new/et"), Box::new(ThumbnailInfo::new()));
        refer_to(
            &mut content,
            &encrypted("mxc://new/e"),
            &mime::IMAGE_PNG,
            9,
            ImageInfo::new(),
            Some(thumbnail),
        )
        .unwrap();
        assert_eq!(content["file"]["url"], "mxc://new/e");
        assert_eq!(content["info"]["thumbnail_file"]["url"], "mxc://new/et");
        assert!(content.get("url").is_none());
        assert!(content["info"].get("thumbnail_url").is_none());
    }

    /// An error as `send_raw` returns it for a response with this status and body.
    fn response_error(status: u16, body: &str) -> anyhow::Error {
        use matrix_sdk::ruma::api::EndpointError;
        use matrix_sdk::ruma::api::client::uiaa::UiaaResponse;
        use matrix_sdk::ruma::api::error::FromHttpResponseError;
        use matrix_sdk::ruma::exports::http;

        let response = http::Response::builder()
            .status(status)
            .body(body.as_bytes())
            .unwrap();
        let error = matrix_sdk::HttpError::Api(Box::new(FromHttpResponseError::Server(
            UiaaResponse::from_http_response(response),
        )));
        anyhow::Error::from(matrix_sdk::Error::from(error)).context("cannot post $x")
    }

    #[test]
    fn rate_limits_are_recognised_with_their_wait() {
        let error = response_error(
            429,
            r#"{"errcode": "M_LIMIT_EXCEEDED", "error": "Too Many Requests", "retry_after_ms": 2500}"#,
        );
        assert!(matches!(
            classify(&error),
            Failure::RateLimited(Some(wait)) if wait == std::time::Duration::from_millis(2500)
        ));
        let error = response_error(
            429,
            r#"{"errcode": "M_LIMIT_EXCEEDED", "error": "slow down"}"#,
        );
        assert!(matches!(classify(&error), Failure::RateLimited(None)));
        // A reverse proxy in front of the homeserver.
        let error = response_error(429, "<html>Too Many Requests</html>");
        assert!(matches!(classify(&error), Failure::RateLimited(None)));
    }

    #[test]
    fn server_errors_are_transient_and_client_errors_permanent() {
        for status in [408, 502] {
            assert!(matches!(
                classify(&response_error(status, "")),
                Failure::Transient
            ));
        }
        let forbidden = response_error(403, r#"{"errcode": "M_FORBIDDEN", "error": "no"}"#);
        assert!(matches!(classify(&forbidden), Failure::Permanent));
        assert!(matches!(
            classify(&anyhow::anyhow!("not a request")),
            Failure::Permanent
        ));
    }
}
