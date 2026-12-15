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
use matrix_sdk::ruma::{OwnedRoomId, UInt};
use matrix_sdk::{Room, RoomMemberships, RoomState};
use serde::Serialize;
use serde_json::Value;
use tracing::{info, warn};

use super::{Archive, ArchivedRoom, KeyFile, media_source, random_passphrase};
use crate::client::Client;
use crate::output::{self, Output};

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
            table.add_row(vec![
                room.name.clone(),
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
    for room in &rooms {
        let encrypted = room.latest_encryption_state().await?.is_encrypted();
        if encrypted && backup {
            backups
                .download_room_keys_for_room(room.room_id())
                .await
                .with_context(|| format!("cannot download the room keys of {}", room.room_id()))?;
        }
        let (events, complete) = history(room, opts.limit).await?;
        info!("{}: {} events", room.room_id(), events.len());

        let mut room_report = RoomReport {
            room_id: room.room_id().to_owned(),
            name: room.display_name().await?.to_string(),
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

        let mut members = std::collections::BTreeMap::new();
        for member in room.members(RoomMemberships::empty()).await? {
            members.insert(
                member.user_id().to_string(),
                member.display_name().map(ToOwned::to_owned),
            );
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
            events,
        });
        report.rooms.push(room_report);
    }

    if opts.keys {
        let ids: BTreeSet<OwnedRoomId> = rooms.iter().map(|r| r.room_id().to_owned()).collect();
        archive.room_keys = export_keys(client, &ids).await?;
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
