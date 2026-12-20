//! `mn export`: the joined rooms of an account into an `Archive`.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::PathBuf;

use anyhow::Context;
use matrix_sdk::deserialized_responses::RawAnySyncOrStrippedState;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::ruma::events::StateEventType;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{OwnedRoomId, RoomId, UInt};
use matrix_sdk::{Room, RoomMemberships, RoomState};
use serde::Serialize;
use serde_json::Value;
use tracing::{info, warn};

use super::{Archive, ArchivedRoom, KeyFile, media_source, random_passphrase};
use crate::client::Client;
use crate::output::{self, Output};
use crate::terminal::progress;

/// Events per `/messages` request.
const PAGE_SIZE: u32 = 500;

pub(crate) struct Options {
    /// Only these rooms; all joined rooms if empty.
    pub(crate) rooms: Vec<OwnedRoomId>,
    /// Only the latest events per room.
    pub(crate) limit: Option<usize>,
    pub(crate) keys: bool,
    pub(crate) media: bool,
}

#[derive(Serialize)]
pub(crate) struct RoomReport {
    room_id: OwnedRoomId,
    name: String,
    events: usize,
    /// Encrypted events whose room key the account does not have.
    undecryptable: usize,
    media: usize,
    /// Files that could not be downloaded; the import links to the original.
    media_failed: usize,
    complete: bool,
    /// The rooms it was upgraded from, newest first; their history is in it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    predecessors: Vec<OwnedRoomId>,
}

#[derive(Serialize)]
pub(crate) struct Report {
    /// The archive written; set by the caller.
    pub(crate) file: PathBuf,
    room_keys: usize,
    rooms: Vec<RoomReport>,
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
            table.add_row(vec![
                name,
                room.room_id.to_string(),
                room.events.to_string(),
                room.undecryptable.to_string(),
                files,
                output::yes_no(room.complete).into(),
            ]);
        }
        format!(
            "{table}
{} room keys
written to {}",
            self.room_keys,
            self.file.display()
        )
    }
}

/// Export the rooms of `client`, which must be caught up on all rooms.
pub(crate) async fn export(client: &Client, opts: &Options) -> anyhow::Result<(Archive, Report)> {
    let user_id = client.user_id().context("not logged in")?.to_owned();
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

    let mut archive = Archive::new(user_id);
    let mut report = Report {
        file: PathBuf::new(),
        room_keys: 0,
        rooms: Vec::new(),
    };
    // The rooms whose room keys go into the archive.
    let mut key_rooms = BTreeSet::new();
    // The rooms exported so far, on their own or in a successor, or left out
    // by --limit.
    let mut done: BTreeSet<OwnedRoomId> = BTreeSet::new();
    let total = rooms.len();
    progress(format_args!("Exporting {total} rooms"));
    for (i, room) in rooms.iter().enumerate() {
        let name = room.display_name().await?.to_string();
        if done.contains(room.room_id()) {
            progress(format_args!(
                "[{}/{total}] {name}: replaced by a newer room, see there",
                i + 1
            ));
            continue;
        }
        progress(format_args!("[{}/{total}] {name}", i + 1));
        done.insert(room.room_id().to_owned());
        let encrypted = room.latest_encryption_state().await?.is_encrypted();
        if encrypted && backup {
            download_room_keys(client, room.room_id()).await?;
        }
        key_rooms.insert(room.room_id().to_owned());
        let (mut events, mut complete) = history(room, opts.limit).await?;

        // The rooms this one was upgraded from, newest first, as far as the
        // account can read them; their history comes before this one's.
        let mut predecessors: Vec<Room> = Vec::new();
        let mut current = room.clone();
        while let Some(predecessor) = current.predecessor_room() {
            let id = predecessor.room_id;
            if done.contains(&id) {
                break;
            }
            if !complete || opts.limit.is_some_and(|l| events.len() >= l) {
                // Cut by --limit: the older rooms stay out on purpose.
                complete = false;
                done.extend(older_rooms(client, &current));
                break;
            }
            let Some(old) = client.get_room(&id) else {
                warn!(
                    "{}: cannot export its predecessor {id}, from before a room upgrade; \
                     this account does not know it",
                    room.room_id()
                );
                break;
            };
            if backup
                && old
                    .latest_encryption_state()
                    .await
                    .is_ok_and(|s| s.is_encrypted())
                && let Err(e) = download_room_keys(client, &id).await
            {
                warn!("{}: {e:#}", room.room_id());
            }
            let limit = opts.limit.map(|l| l.saturating_sub(events.len()));
            let (mut older, older_complete) = match history(&old, limit).await {
                Ok(history) => history,
                Err(e) => {
                    warn!(
                        "{}: cannot export its predecessor {id}: {e:#}",
                        room.room_id()
                    );
                    break;
                }
            };
            older.append(&mut events);
            events = older;
            complete = older_complete;
            key_rooms.insert(id.clone());
            done.insert(id);
            predecessors.push(old.clone());
            current = old;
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
            undecryptable: events
                .iter()
                .filter(|e| {
                    e["type"] == "m.room.encrypted" && e["content"]["ciphertext"].is_string()
                })
                .count(),
            media: 0,
            media_failed: 0,
            complete,
            predecessors: predecessors
                .iter()
                .map(|p| p.room_id().to_owned())
                .collect(),
        };
        if opts.media {
            for (uri, source) in events.iter().filter_map(media_source) {
                if archive.media.contains_key(&uri) {
                    continue;
                }
                let request = MediaRequestParameters {
                    source,
                    format: MediaFormat::File,
                };
                match client.media().get_media_content(&request, false).await {
                    Ok(data) => {
                        archive.media.insert(uri, data);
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
            avatar(client, &mut archive, room, opts.media, &mut room_report).await
        };

        // Newest first, so a current display name wins over an older one.
        let mut members = std::collections::BTreeMap::new();
        for member in room.members(RoomMemberships::empty()).await? {
            members.insert(
                member.user_id().to_string(),
                member.display_name().map(ToOwned::to_owned),
            );
        }
        for r in &predecessors {
            let old_members = r
                .members(RoomMemberships::empty())
                .await
                .inspect_err(|e| warn!("cannot read the members of {}: {e}", r.room_id()))
                .unwrap_or_default();
            for member in old_members {
                members
                    .entry(member.user_id().to_string())
                    .or_insert_with(|| member.display_name().map(ToOwned::to_owned));
            }
        }
        archive.rooms.push(ArchivedRoom {
            room_id: room.room_id().to_owned(),
            name: room.name(),
            display_name: room_report.name.clone(),
            topic: room.topic(),
            is_direct,
            avatar,
            is_encrypted: encrypted,
            members,
            complete,
            predecessors: room_report.predecessors.clone(),
            events,
        });
        let mut summary = format!("{} events", room_report.events);
        if opts.media {
            summary.push_str(&format!(", {} files", room_report.media));
        }
        progress(format_args!("    {summary}"));
        report.rooms.push(room_report);
    }

    if opts.keys {
        progress(format_args!("Exporting the room keys"));
        archive.room_keys = export_keys(client, &key_rooms).await?;
        report.room_keys = archive.room_keys.len();
    }
    Ok((archive, report))
}

/// The `m.room.avatar` content of `room`, if it has an avatar; with `media`,
/// its file goes into the archive (and counts in `report`). A failure only
/// costs the avatar.
async fn avatar(
    client: &Client,
    archive: &mut Archive,
    room: &Room,
    media: bool,
    report: &mut RoomReport,
) -> Option<Value> {
    let state = match room.get_state_event(StateEventType::RoomAvatar, "").await {
        Ok(Some(RawAnySyncOrStrippedState::Sync(raw))) => raw,
        Ok(_) => return None,
        Err(e) => {
            warn!("cannot read the avatar of {}: {e}", room.room_id());
            return None;
        }
    };
    let content = serde_json::from_str::<Value>(state.json().get()).ok()?["content"].take();
    let uri = content["url"].as_str()?.to_owned();
    if media && !archive.media.contains_key(&uri) {
        let request = MediaRequestParameters {
            source: MediaSource::Plain(uri.as_str().into()),
            format: MediaFormat::File,
        };
        match client.media().get_media_content(&request, false).await {
            Ok(data) => {
                archive.media.insert(uri.clone(), data);
                report.media += 1;
            }
            Err(e) => {
                warn!("cannot download the avatar of {}: {e}", room.room_id());
                report.media_failed += 1;
            }
        }
    }
    Some(content)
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

async fn download_room_keys(client: &Client, room_id: &RoomId) -> anyhow::Result<()> {
    client
        .encryption()
        .backups()
        .download_room_keys_for_room(room_id)
        .await
        .with_context(|| format!("cannot download the room keys of {room_id}"))
}

/// The timeline of `room`, oldest first: everything the account can see, or
/// the latest `limit` events. Also whether that is everything.
async fn history(room: &Room, limit: Option<usize>) -> anyhow::Result<(Vec<Value>, bool)> {
    let mut events = Vec::new();
    let mut from = None;
    let complete = loop {
        let wanted = match limit {
            Some(limit) if events.len() >= limit => break false,
            Some(limit) => PAGE_SIZE.min(u32::try_from(limit - events.len()).unwrap_or(PAGE_SIZE)),
            None => PAGE_SIZE,
        };
        let mut options = MessagesOptions::backward();
        options.from = from.clone();
        options.limit = UInt::from(wanted);
        let page = room
            .messages(options)
            .await
            .with_context(|| format!("cannot page through {}", room.room_id()))?;
        for event in page.chunk {
            events.push(serde_json::from_str::<Value>(
                event.into_raw().json().get(),
            )?);
        }
        // An empty page is not the end (the server may have filtered out a
        // whole page), only a missing `end` is.
        match page.end {
            Some(end) if Some(&end) != from.as_ref() => from = Some(end),
            _ => break true,
        }
    };
    events.reverse();
    Ok((events, complete))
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
