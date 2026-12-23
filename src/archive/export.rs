//! `mn export`: the joined rooms of an account into an archive, room by room.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use matrix_sdk::room::{Messages, MessagesOptions, RoomMember};
use matrix_sdk::ruma::api::error::ErrorKind;
use matrix_sdk::ruma::events::StateEventType;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedRoomId, RoomId, UInt};
use matrix_sdk::{Room, RoomMemberships, RoomState};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use super::partial::{Content, Job, Partial, RoomFiles, RoomPart};
use super::update::{self, Known, KnownHistory};
use super::{
    Archive, ArchivedRoom, Header, IndexEntry, KeyFile, is_undecryptable, media_source,
    random_passphrase,
};
use crate::client::Client;
use crate::output::{self, Output};
use crate::terminal::progress;

/// Events per `/messages` request.
const PAGE_SIZE: u32 = 500;

/// Requests per page before a room is given up. Each retry waits longer and
/// asks for half as many events: a homeserver that has to backfill a
/// federated room may time out on a large page but answer a small one.
const PAGE_ATTEMPTS: u32 = 4;

/// How long one attempt may take. The SDK itself repeats a request that
/// fails with e.g. a 502 for up to 15 minutes, always with the same size.
const PAGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Good pages in a row before a reduced page size is doubled.
const GROW_AFTER: u32 = 5;

/// The page size for the history of one room. It stays at what the server
/// could answer and grows again after some good pages: the failure may have
/// been a short outage. Each time that turns out wrong, the next try waits
/// twice as long, as every failed attempt can cost a minute.
struct PageSize {
    size: u32,
    /// Pages answered in a row at this size.
    good: u32,
    /// How many of them it takes to double the size.
    grow_after: u32,
    /// Whether the last change was to double it, and it is not proven yet.
    grown: bool,
}

impl PageSize {
    fn new() -> Self {
        Self {
            size: PAGE_SIZE,
            good: 0,
            grow_after: GROW_AFTER,
            grown: false,
        }
    }

    /// The server was asked for `wanted` events and could answer `answered`.
    fn update(&mut self, wanted: u32, answered: u32) {
        if answered < wanted {
            if self.grown {
                self.grow_after = self.grow_after.saturating_mul(2);
            }
            self.size = answered;
            self.good = 0;
            self.grown = false;
            return;
        }
        self.good += 1;
        if self.good < self.grow_after {
            return;
        }
        self.good = 0;
        if self.grown {
            // The server can do this size; a later failure is a new outage.
            self.grown = false;
            self.grow_after = GROW_AFTER;
        }
        if self.size < PAGE_SIZE {
            self.size = (self.size * 2).min(PAGE_SIZE);
            self.grown = true;
        }
    }
}

/// How long the room keys of one room may take, including their import; for
/// repeated errors the SDK alone would take up to 15 minutes.
const KEYS_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub(crate) struct Options {
    /// Only these rooms; all joined rooms if empty.
    pub(crate) rooms: Vec<OwnedRoomId>,
    /// Only the latest events per room.
    pub(crate) limit: Option<usize>,
    pub(crate) keys: bool,
    pub(crate) media: bool,
}

/// Where the archive goes.
pub(crate) struct Target<'a> {
    pub(crate) file: &'a Path,
    pub(crate) passphrase: &'a str,
    /// Add to the archive that is there.
    pub(crate) update: bool,
    /// Replace a file that is there.
    pub(crate) force: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RoomReport {
    room_id: OwnedRoomId,
    name: String,
    events: usize,
    /// How many of them the archive did not have before the update.
    #[serde(skip_serializing_if = "Option::is_none")]
    new_events: Option<usize>,
    /// Encrypted events whose room key the account does not have.
    undecryptable: usize,
    /// Files downloaded, i.e. for an update without those the archive had.
    media: usize,
    /// Files that could not be downloaded; the import links to the original.
    media_failed: usize,
    complete: bool,
    /// The rooms it was upgraded from, newest first; their history is in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    predecessors: Vec<OwnedRoomId>,
    /// The room it was upgraded from that the account cannot read; the
    /// history before that upgrade is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    missing_predecessors: Vec<OwnedRoomId>,
    /// The exported room that has what was exported of the history from
    /// before the upgrade instead: another one upgraded from the same room,
    /// or that room itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    earlier_history_in: Option<OwnedRoomId>,
    /// What the server failed to deliver; empty if nothing is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    errors: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    /// The archive written.
    pub(crate) file: PathBuf,
    room_keys: usize,
    rooms: Vec<RoomReport>,
    /// The rooms an update left in the archive as they were: not selected,
    /// or the account is not in them any more.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_rooms: Option<Vec<KeptRoom>>,
}

#[derive(Serialize)]
struct KeptRoom {
    room_id: OwnedRoomId,
    name: String,
}

impl Output for Report {
    fn human(&self) -> String {
        let mut table = output::table();
        table.set_header(vec![
            "NAME",
            "ROOM ID",
            "EVENTS",
            "UNDECRYPTABLE",
            "FILES",
            "COMPLETE",
        ]);
        for room in &self.rooms {
            let files = match room.media_failed {
                0 => room.media.to_string(),
                failed => format!("{} ({failed} failed)", room.media),
            };
            let name = match room.predecessors.len() {
                0 => room.name.clone(),
                1 => format!("{} (+1 earlier room)", room.name),
                n => format!("{} (+{n} earlier rooms)", room.name),
            };
            let events = match room.new_events {
                None => room.events.to_string(),
                Some(new) => format!("{} ({new} new)", room.events),
            };
            table.add_row(vec![
                name,
                room.room_id.to_string(),
                events,
                room.undecryptable.to_string(),
                files,
                if room.errors.is_empty() {
                    output::yes_no(room.complete).into()
                } else {
                    "no (failed)".into()
                },
            ]);
        }
        let mut out = format!(
            "{table}
{} room keys
written to {}",
            self.room_keys,
            self.file.display()
        );
        for room in self.kept_rooms.iter().flatten() {
            out.push_str(&format!(
                "\n{} ({}): not updated, kept as it was",
                room.name, room.room_id
            ));
        }
        for room in &self.rooms {
            for id in &room.missing_predecessors {
                out.push_str(&format!(
                    "\n{} ({}): without the history from before a room upgrade; \
                     this account cannot read {id}",
                    room.name, room.room_id
                ));
            }
            if let Some(id) = &room.earlier_history_in {
                out.push_str(&format!(
                    "\n{} ({}): what was exported of the history from before a room \
                     upgrade is in {id}",
                    room.name, room.room_id
                ));
            }
            for error in &room.errors {
                out.push_str(&format!(
                    "\n{} ({}): incomplete: {error}",
                    room.name, room.room_id
                ));
            }
        }
        out
    }
}

#[cfg(test)]
impl RoomReport {
    pub(super) fn for_test(room: &ArchivedRoom) -> Self {
        Self {
            room_id: room.room_id.clone(),
            name: room.display_name.clone(),
            events: room.events.len(),
            new_events: None,
            undecryptable: 0,
            media: 0,
            media_failed: 0,
            complete: room.complete,
            predecessors: Vec::new(),
            missing_predecessors: Vec::new(),
            earlier_history_in: None,
            errors: Vec::new(),
        }
    }
}

impl Report {
    /// Rooms the server failed to deliver in full.
    pub(crate) fn failed(&self) -> usize {
        self.rooms.iter().filter(|r| !r.errors.is_empty()).count()
    }
}

/// Export the rooms of `client`, which must be caught up on all rooms, or go on
/// with an interrupted export. To update an archive, only what is missing there
/// is fetched.
///
/// Each room is on the disk (encrypted, see `Partial`) before the next one is
/// fetched, and each file before the next one.
pub(crate) async fn export(
    client: &Client,
    opts: &Options,
    target: &Target<'_>,
) -> anyhow::Result<Report> {
    let user_id = client.user_id().context("not logged in")?.to_owned();
    let old = if target.update {
        progress(format_args!("Reading {}", target.file.display()));
        Some(Archive::read_without_media(target.file, target.passphrase)?)
    } else {
        None
    };
    if let Some(old) = &old {
        anyhow::ensure!(
            old.user_id == user_id,
            "the archive is from {}, not from {user_id}",
            old.user_id
        );
    }
    let mut rooms: Vec<Room> = if opts.rooms.is_empty() {
        client.joined_rooms()
    } else {
        opts.rooms
            .iter()
            .map(|id| match client.get_room(id) {
                Some(room) if room.state() == RoomState::Joined => Ok(room),
                _ => anyhow::bail!("{user_id} is not in {id}"),
            })
            .collect::<anyhow::Result<_>>()?
    };
    rooms.sort_by(|a, b| a.room_id().cmp(b.room_id()));
    // Successors first: a room upgraded into another exported one goes into
    // that one's history, if its chain of predecessors gets there.
    let ids: BTreeSet<OwnedRoomId> = rooms.iter().map(|r| r.room_id().to_owned()).collect();
    rooms.sort_by_cached_key(|r| (successors_among(client, r, &ids), r.room_id().to_owned()));

    let backups = client.encryption().backups();
    let backup = backups.are_enabled().await;
    if !backup {
        warn!(
            "no active key backup on this device; only the room keys this device has \
             are exported, and only the messages it can decrypt"
        );
    }

    let mut job = Job {
        user_id,
        rooms: opts.rooms.clone(),
        limit: opts.limit,
        keys: opts.keys,
        media: opts.media,
        updates: old.as_ref().map(|old| old.exported_at.clone()),
    };
    job.rooms.sort();
    let (partial, states) = Partial::open(target.file, job, target.passphrase)?;
    export_into(partial, states, client, opts, target, rooms, backup, old)
        .await
        .context("the export is not finished; repeat the command to go on where it stopped")
}

/// Export what is missing in `partial`, which has the rooms in `states`, and
/// make the archive of it.
#[expect(clippy::too_many_arguments, reason = "the second half of `export`")]
async fn export_into(
    mut partial: Partial,
    mut states: Vec<RoomPart>,
    client: &Client,
    opts: &Options,
    target: &Target<'_>,
    rooms: Vec<Room>,
    backup: bool,
    old: Option<Archive>,
) -> anyhow::Result<Report> {
    let user_id = client.user_id().context("not logged in")?.to_owned();
    let ids: BTreeSet<OwnedRoomId> = rooms.iter().map(|r| r.room_id().to_owned()).collect();
    let updating = old.is_some();
    // `have`: the files the new archive will have so far.
    let (mut known, mut have, mut room_keys) = match old {
        Some(old) => (
            Known::new(old.rooms),
            old.media.into_keys().collect::<HashSet<String>>(),
            old.room_keys,
        ),
        None => (Known::default(), HashSet::new(), Vec::new()),
    };
    // The rooms whose room keys go into the archive.
    let mut key_rooms = BTreeSet::new();
    // The rooms exported so far and in which one their history is: their own
    // or a successor.
    let mut history_in: BTreeMap<OwnedRoomId, OwnedRoomId> = BTreeMap::new();
    // The rooms this update does not touch keep the history they took along.
    for kept in known.others(&ids) {
        for id in &kept.predecessors {
            history_in.insert(id.clone(), kept.room_id.clone());
        }
    }
    // Older rooms not exported on their own, as --limit cut their successor.
    let mut left_out: BTreeSet<OwnedRoomId> = BTreeSet::new();
    // What an interrupted run got done.
    for state in &states {
        let room_id = &state.index.room_id;
        for id in std::iter::once(room_id).chain(&state.index.predecessors) {
            history_in.insert(id.clone(), room_id.clone());
            key_rooms.insert(id.clone());
            known.take(id);
        }
        left_out.extend(state.left_out.iter().cloned());
        have.extend(state.downloaded.iter().cloned());
    }
    let finished: BTreeSet<OwnedRoomId> = states.iter().map(|s| s.index.room_id.clone()).collect();
    let total = rooms.len();
    progress(format_args!("Exporting {total} rooms"));
    if !finished.is_empty() {
        progress(format_args!(
            "Going on with an interrupted export that has {} of them",
            finished.len()
        ));
    }
    for (i, room) in rooms.iter().enumerate() {
        if finished.contains(room.room_id()) {
            continue;
        }
        let name = room.display_name().await?.to_string();
        if history_in.contains_key(room.room_id()) || left_out.contains(room.room_id()) {
            progress(format_args!(
                "[{}/{total}] {name}: replaced by a newer room, see there",
                i + 1
            ));
            continue;
        }
        progress(format_args!("[{}/{total}] {name}", i + 1));
        history_in.insert(room.room_id().to_owned(), room.room_id().to_owned());
        let mut newly_left_out = Vec::new();
        let mut errors = Vec::new();
        let mut encrypted = match room.latest_encryption_state().await {
            Ok(state) => state.is_encrypted(),
            Err(e) => {
                warn!("{}: cannot tell if it is encrypted: {e}", room.room_id());
                errors.push(format!("cannot tell if it is encrypted: {e}"));
                // The import must not post it in the clear by mistake.
                true
            }
        };
        if encrypted
            && backup
            && let Err(e) = download_room_keys(client, room.room_id()).await
        {
            warn!("{e:#}");
            errors.push(format!("{e:#}"));
        }
        key_rooms.insert(room.room_id().to_owned());
        // How many events the archive had.
        let archived = known.take(room.room_id()).unwrap_or_default();
        let mut known_events = archived.events.len();
        // The archive may know rooms the account has forgotten.
        let mut archived_predecessor = archived.predecessor.clone();
        let (mut events, mut complete, error) = history(room, opts.limit, archived).await;
        errors.extend(error.map(|e| format!("{e:#}")));

        // The rooms this one was upgraded from, newest first, as far as the
        // account can read them; their history comes before this one's.
        let mut predecessors: Vec<OwnedRoomId> = Vec::new();
        // Those of them the account still knows.
        let mut old_rooms: Vec<Room> = Vec::new();
        let mut missing_predecessors = Vec::new();
        let mut earlier_history_in = None;
        let mut current = Some(room.clone());
        while let Some(id) = current
            .as_ref()
            .and_then(|r| r.predecessor_room())
            .map(|p| p.room_id)
            .or_else(|| archived_predecessor.take())
        {
            // If a room that has become part of this one had it, it moves along.
            if let Some(holder) = history_in.get(&id)
                && !predecessors.contains(holder)
            {
                // Else a loop: this room has it all.
                if holder != room.room_id() {
                    complete = false;
                    earlier_history_in = Some(holder.clone());
                }
                break;
            }
            if opts.limit.is_some_and(|l| events.len() >= l) {
                // Cut by --limit: the older rooms stay out on purpose.
                complete = false;
                newly_left_out.extend(current.iter().flat_map(|r| older_rooms(client, r)));
                break;
            }
            let mut archived = known.take(&id).unwrap_or_default();
            known_events += archived.events.len();
            archived_predecessor = archived.predecessor.take();
            let Some(old) = client.get_room(&id) else {
                if !archived.events.is_empty() {
                    archived.events.append(&mut events);
                    events = archived.events;
                    complete &= archived.whole;
                    history_in.insert(id.clone(), room.room_id().to_owned());
                    predecessors.push(id);
                    current = None;
                    continue;
                }
                warn!(
                    "{}: cannot export its predecessor {id}, from before a room upgrade; \
                     this account does not know it",
                    room.room_id()
                );
                complete = false;
                missing_predecessors.push(id);
                break;
            };
            let mut keys_error = None;
            let old_encrypted = old
                .latest_encryption_state()
                .await
                .map_or(true, |s| s.is_encrypted());
            encrypted |= old_encrypted;
            if backup
                && old_encrypted
                && let Err(e) = download_room_keys(client, &id).await
            {
                warn!("{}: {e:#}", room.room_id());
                keys_error = Some(format!("{e:#}"));
            }
            let limit = opts.limit.map(|l| l.saturating_sub(events.len()));
            let (mut older, older_complete, older_error) = history(&old, limit, archived).await;
            if older.is_empty()
                && let Some(e) = &older_error
                && is_forbidden(e)
            {
                // Expected, e.g. after leaving the old room: nothing a later
                // export could fetch.
                warn!(
                    "{}: cannot export its predecessor {id}: {e:#}",
                    room.room_id()
                );
                complete = false;
                missing_predecessors.push(id);
                break;
            }
            older.append(&mut events);
            events = older;
            complete &= older_complete;
            errors.extend(keys_error);
            errors.extend(older_error.map(|e| format!("{e:#}")));
            key_rooms.insert(id.clone());
            history_in.insert(id.clone(), room.room_id().to_owned());
            predecessors.push(id);
            old_rooms.push(old.clone());
            current = Some(old);
        }
        info!(
            "{}: {} events, {} predecessors",
            room.room_id(),
            events.len(),
            predecessors.len()
        );

        let mut room_report = RoomReport {
            room_id: room.room_id().to_owned(),
            name,
            events: events.len(),
            new_events: updating.then(|| events.len().saturating_sub(known_events)),
            undecryptable: events.iter().filter(|e| is_undecryptable(e)).count(),
            media: 0,
            media_failed: 0,
            complete,
            predecessors,
            missing_predecessors,
            earlier_history_in,
            errors,
        };
        let mut files = partial.files();
        if opts.media {
            for (uri, source) in events.iter().filter_map(media_source) {
                if have.contains(&uri) || files.has(&uri) {
                    continue;
                }
                if files.take_leftover(&uri) {
                    room_report.media += 1;
                    continue;
                }
                let request = MediaRequestParameters {
                    source,
                    format: MediaFormat::File,
                };
                match client.media().get_media_content(&request, false).await {
                    Ok(data) => {
                        files.add(uri, &data)?;
                        room_report.media += 1;
                    }
                    Err(e) => {
                        warn!("cannot download {uri}: {e}");
                        room_report.media_failed += 1;
                    }
                }
            }
        }

        let is_direct = room.is_direct().await?;
        let avatar = if is_direct {
            None
        } else {
            let old = known.room(room.room_id()).and_then(|r| r.avatar.clone());
            avatar(
                client,
                opts.media.then_some((&mut files, &have)),
                room,
                old,
                &mut room_report,
            )
            .await?
        };
        let downloaded = files.finish()?;

        // Newest first, so a current display name wins over an older one.
        let mut members = std::collections::BTreeMap::new();
        let current_members = members_of(room, &mut room_report.errors).await;
        for member in current_members {
            members.insert(
                member.user_id().to_string(),
                member.display_name().map(ToOwned::to_owned),
            );
        }
        for r in &old_rooms {
            let old_members = members_of(r, &mut room_report.errors).await;
            for member in old_members {
                members
                    .entry(member.user_id().to_string())
                    .or_insert_with(|| member.display_name().map(ToOwned::to_owned));
            }
        }
        // Those the server does not name any more.
        for id in std::iter::once(&room_report.room_id).chain(&room_report.predecessors) {
            for (user_id, name) in known.room(id).iter().flat_map(|r| &r.members) {
                members
                    .entry(user_id.clone())
                    .or_insert_with(|| name.clone());
            }
        }
        let archived = ArchivedRoom {
            room_id: room.room_id().to_owned(),
            name: room.name(),
            display_name: room_report.name.clone(),
            topic: room.topic(),
            is_direct,
            avatar,
            is_encrypted: encrypted,
            members,
            complete,
            errors: room_report.errors.clone(),
            predecessors: room_report.predecessors.clone(),
            events,
        };
        let mut summary = format!("{} events", room_report.events);
        if let Some(new) = room_report.new_events {
            summary.push_str(&format!(" ({new} new)"));
        }
        if opts.media {
            summary.push_str(&format!(", {} files", room_report.media));
        }
        if !room_report.errors.is_empty() {
            summary.push_str(", incomplete (see the report)");
        }
        have.extend(downloaded.iter().cloned());
        left_out.extend(newly_left_out.iter().cloned());
        let state = RoomPart {
            report: room_report,
            index: IndexEntry::new(&archived),
            media: update::media_uris(std::slice::from_ref(&archived)),
            downloaded,
            left_out: newly_left_out,
        };
        partial.add_room(&archived, &state)?;
        states.push(state);
        progress(format_args!("    {summary}"));
    }

    if opts.keys {
        progress(format_args!("Exporting the room keys"));
        let keys = export_keys(client, &key_rooms).await?;
        room_keys = update::merge_keys(room_keys, keys);
    }

    let kept = known.into_rest(|id| history_in.contains_key(id));
    let mut report = Report {
        file: target.file.to_owned(),
        room_keys: room_keys.len(),
        rooms: Vec::new(),
        kept_rooms: updating.then(|| {
            kept.iter()
                .map(|r| KeptRoom {
                    room_id: r.room_id.clone(),
                    name: r.display_name.clone(),
                })
                .collect()
        }),
    };
    let mut media = update::media_uris(&kept);
    let mut index = Vec::new();
    let mut downloaded = HashSet::new();
    for state in states {
        media.extend(state.media);
        downloaded.extend(state.downloaded);
        index.push(state.index);
        report.rooms.push(state.report);
    }
    index.extend(kept.iter().map(IndexEntry::new));

    progress(format_args!("Writing {}", target.file.display()));
    let content = Content {
        header: Header::new(user_id, partial.started_at.clone(), index),
        kept,
        room_keys: &room_keys,
        media,
        downloaded,
        update: target.update,
        replace: target.force || target.update,
    };
    partial.assemble(target.file, target.passphrase, content)?;
    Ok(report)
}

/// The `m.room.avatar` content of `room`, if it has an avatar; its file goes
/// into `files`, if given, unless the archive has it already (and counts in
/// `report`). If the server does not deliver it, it is the `old` one from the
/// archive to update.
async fn avatar(
    client: &Client,
    files: Option<(&mut RoomFiles<'_>, &HashSet<String>)>,
    room: &Room,
    old: Option<Value>,
    report: &mut RoomReport,
) -> anyhow::Result<Option<Value>> {
    let state = match room.get_state_event(StateEventType::RoomAvatar, "").await {
        Ok(Some(RawAnySyncOrStrippedState::Sync(raw))) => raw,
        Ok(_) => return Ok(None),
        Err(e) => {
            warn!("cannot read the avatar of {}: {e}", room.room_id());
            return Ok(old);
        }
    };
    let content = serde_json::from_str::<Value>(state.json().get())
        .map(|mut event| event["content"].take())
        .unwrap_or_default();
    let Some(uri) = content["url"].as_str().map(ToOwned::to_owned) else {
        return Ok(None);
    };
    if let Some((files, have)) = files
        && !have.contains(&uri)
        && !files.has(&uri)
        && !files.take_leftover(&uri)
    {
        let request = MediaRequestParameters {
            source: MediaSource::Plain(uri.as_str().into()),
            format: MediaFormat::File,
        };
        match client.media().get_media_content(&request, false).await {
            Ok(data) => {
                files.add(uri, &data)?;
                report.media += 1;
            }
            Err(e) => {
                warn!("cannot download the avatar of {}: {e}", room.room_id());
                report.media_failed += 1;
            }
        }
    }
    Ok(Some(content))
}

/// How many successors of `room` (rooms it was upgraded into) are among
/// `ids`, one after the other.
fn successors_among(client: &Client, room: &Room, ids: &BTreeSet<OwnedRoomId>) -> usize {
    let mut seen = BTreeSet::new();
    let mut successor = room.successor_room();
    while let Some(next) = successor {
        if !ids.contains(&next.room_id) || !seen.insert(next.room_id.clone()) {
            break;
        }
        successor = client
            .get_room(&next.room_id)
            .and_then(|r| r.successor_room());
    }
    seen.len()
}

/// The rooms `room` was upgraded from, as far as the account knows them.
fn older_rooms(client: &Client, room: &Room) -> Vec<OwnedRoomId> {
    let mut older: Vec<OwnedRoomId> = Vec::new();
    let mut predecessor = room.predecessor_room();
    while let Some(previous) = predecessor {
        if previous.room_id == room.room_id() || older.contains(&previous.room_id) {
            break;
        }
        predecessor = client
            .get_room(&previous.room_id)
            .and_then(|r| r.predecessor_room());
        older.push(previous.room_id);
    }
    older
}

/// The members of `room`, also those who left; if the server does not deliver
/// them, those known from the sync. That is an error for the report, unless
/// the server refuses, as it may for a room the account has left.
async fn members_of(room: &Room, errors: &mut Vec<String>) -> Vec<RoomMember> {
    match room.members(RoomMemberships::empty()).await {
        Ok(members) => members,
        Err(e) => {
            let e = anyhow::Error::from(e)
                .context(format!("cannot read the members of {}", room.room_id()));
            warn!("{e:#}");
            if !is_forbidden(&e) {
                errors.push(format!("{e:#}"));
            }
            room.members_no_sync(RoomMemberships::empty())
                .await
                .unwrap_or_default()
        }
    }
}

async fn download_room_keys(client: &Client, room_id: &RoomId) -> anyhow::Result<()> {
    let backups = client.encryption().backups();
    let download = backups.download_room_keys_for_room(room_id);
    match tokio::time::timeout(KEYS_TIMEOUT, download).await {
        Ok(result) => result.map_err(anyhow::Error::from),
        Err(_) => Err(anyhow::anyhow!(
            "not done within {} minutes",
            KEYS_TIMEOUT.as_secs() / 60
        )),
    }
    .with_context(|| format!("cannot download the room keys of {room_id}"))
}

/// The timeline of `room`, oldest first: everything the account can see, or
/// the latest `limit` events. Also whether that is everything and, if the
/// server stopped delivering it, why: the events up to then are kept, so one
/// room that fails does not cost the whole export.
///
/// With `known` events from an archive, it only goes back a bit into those,
/// unless they are not the whole history themselves; see
/// `KnownHistory::combine` for what happens if it does not get there.
async fn history(
    room: &Room,
    limit: Option<usize>,
    known: KnownHistory,
) -> (Vec<Value>, bool, Option<anyhow::Error>) {
    let known_ids = update::event_ids(&known.events);
    let mut seen = 0;
    let mut events = Vec::new();
    let mut from = None;
    let mut error = None;
    let mut page_size = PageSize::new();
    let complete = loop {
        let wanted = match limit {
            Some(limit) if events.len() >= limit => break false,
            Some(limit) => {
                let left = u32::try_from(limit - events.len()).unwrap_or(PAGE_SIZE);
                page_size.size.min(left)
            }
            None => page_size.size,
        };
        let page = match page(room, from.clone(), wanted).await {
            Ok((page, answered)) => {
                page_size.update(wanted, answered);
                page
            }
            Err(e) => {
                warn!(
                    "{}: giving up after {} events: {e:#}",
                    room.room_id(),
                    events.len()
                );
                error = Some(e);
                break false;
            }
        };
        for event in page.chunk {
            match serde_json::from_str::<Value>(event.into_raw().json().get()) {
                Ok(event) => {
                    if event["event_id"]
                        .as_str()
                        .is_some_and(|id| known_ids.contains(id))
                    {
                        seen += 1;
                    }
                    events.push(event);
                }
                Err(e) => warn!("{}: skipping an unreadable event: {e}", room.room_id()),
            }
        }
        if known.reached(seen) {
            break true;
        }
        // An empty page is not the end (the server may have filtered out a
        // whole page), only a missing `end` is.
        match page.end {
            Some(end) if Some(&end) != from.as_ref() => from = Some(end),
            _ => break true,
        }
    };
    events.reverse();
    let updating = !known.events.is_empty();
    let forbidden = error.as_ref().is_some_and(is_forbidden);
    let (mut events, complete, error) = known.combine(events, complete, error, forbidden);
    if !updating {
        return (events, complete, error);
    }
    // The key may have turned up since, e.g. in the key backup.
    for event in events.iter_mut().filter(|e| is_undecryptable(e)) {
        if let Some(decrypted) = decrypt(room, event).await {
            *event = decrypted;
        }
    }
    (events, complete, error)
}

/// `event` of `room` decrypted, if its room key is there.
async fn decrypt(room: &Room, event: &Value) -> Option<Value> {
    let raw = Raw::<OriginalSyncRoomEncryptedEvent>::from_json_string(event.to_string()).ok()?;
    let decrypted = room.decrypt_event(&raw, None).await.ok()?;
    serde_json::from_str(decrypted.into_raw().json().get()).ok()
}

/// One page of `room`'s history before `from`, retried with smaller pages.
/// Also the page size that worked.
async fn page(room: &Room, from: Option<String>, limit: u32) -> anyhow::Result<(Messages, u32)> {
    let mut limit = limit;
    let mut attempt = 1;
    loop {
        let mut options = MessagesOptions::backward();
        options.from = from.clone();
        options.limit = UInt::from(limit);
        let result = match tokio::time::timeout(PAGE_TIMEOUT, room.messages(options)).await {
            Ok(result) => result.map_err(anyhow::Error::from),
            Err(_) => Err(anyhow::anyhow!(
                "no usable answer within {}s",
                PAGE_TIMEOUT.as_secs()
            )),
        };
        match result {
            Ok(page) => return Ok((page, limit)),
            Err(e) if attempt < PAGE_ATTEMPTS && !is_forbidden(&e) => {
                limit = (limit / 2).max(1);
                let wait = Duration::from_secs(2u64.pow(attempt));
                warn!(
                    "{}: {e:#}; retrying in {}s with {limit} events",
                    room.room_id(),
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
                attempt += 1;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("cannot page through {}", room.room_id()));
            }
        }
    }
}

/// Whether the server refused a request for good, so that repeating it is
/// no use.
fn is_forbidden(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<matrix_sdk::Error>()
        .and_then(matrix_sdk::Error::client_api_error_kind)
        .is_some_and(|kind| matches!(kind, ErrorKind::Forbidden))
}

/// The room keys of `rooms` this device has (after the key backup download).
async fn export_keys(
    client: &Client,
    rooms: &BTreeSet<OwnedRoomId>,
) -> anyhow::Result<Vec<matrix_sdk_crypto::olm::ExportedRoomKey>> {
    let file = KeyFile::create(client)?;
    let passphrase = random_passphrase();
    client
        .encryption()
        .export_room_keys(file.path.clone(), &passphrase, |session| {
            rooms.contains(session.room_id())
        })
        .await
        .context("cannot export the room keys")?;
    let reader = File::open(&file.path)?;
    matrix_sdk_crypto::decrypt_room_key_export(reader, &passphrase)
        .context("cannot read the exported room keys")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(size: &mut PageSize, pages: u32) {
        for _ in 0..pages {
            size.update(size.size, size.size);
        }
    }

    #[test]
    fn page_size_recovers_after_an_outage() {
        let mut size = PageSize::new();
        size.update(500, 125);
        answer(&mut size, 4);
        assert_eq!(size.size, 125);
        answer(&mut size, 1);
        assert_eq!(size.size, 250);
        answer(&mut size, 5);
        assert_eq!(size.size, 500);
        answer(&mut size, 100);
        assert_eq!(size.size, 500);

        // A second outage is not held against the growth back then.
        size.update(500, 250);
        answer(&mut size, 5);
        assert_eq!(size.size, 500);
    }

    #[test]
    fn page_size_grows_less_often_on_a_slow_server() {
        let mut size = PageSize::new();
        size.update(500, 62);
        answer(&mut size, 5);
        assert_eq!(size.size, 124);
        size.update(124, 62);
        answer(&mut size, 9);
        assert_eq!(size.size, 62);
        answer(&mut size, 1);
        assert_eq!(size.size, 124);
    }
}
