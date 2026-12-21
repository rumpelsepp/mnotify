//! `mn export` and `mn import`: the rooms of an account with their history,
//! media and room keys in one passphrase-encrypted file, and that history
//! posted into new rooms by another account (or the same one).
//!
//! The file is a tar of JSON files and the media, compressed with zstd and
//! encrypted with age and a passphrase (scrypt), so it can be unpacked
//! without mn, too: `age -d archive.tar.zst.age | zstd -d | tar x`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use anyhow::{Context, bail};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{MxcUri, OwnedRoomId, OwnedUserId, RoomId, UserId};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::Client;

pub(crate) mod export;
pub(crate) mod import;
mod update;

const FORMAT: &str = "mnotify-archive";
const VERSION: u32 = 1;

/// The content of an archive file: a tar with `archive.json` (this struct
/// without the skipped fields, plus an index of the rooms, see `Header`)
/// first, then `rooms/<room id>.json`, `room_keys.json` and
/// `media/<server>/<media id>`.
#[derive(Serialize, Deserialize)]
pub(crate) struct Archive {
    /// Always `mnotify-archive`.
    format: String,
    version: u32,
    /// The account the archive was exported from.
    pub(crate) user_id: OwnedUserId,
    /// When it was exported or last updated (RFC 3339).
    pub(crate) exported_at: String,
    #[serde(skip)]
    pub(crate) rooms: Vec<ArchivedRoom>,
    /// The decrypted files the events refer to, by their `mxc://` URI.
    #[serde(skip)]
    pub(crate) media: BTreeMap<String, Vec<u8>>,
    /// The room keys, as in a decrypted Element key export.
    #[serde(skip)]
    pub(crate) room_keys: Vec<ExportedRoomKey>,
}

/// The default file name of an export of `user_id` at `time`:
/// `mn-export-<localpart>_<server>-<YYYYmmdd-HHMMSS>.tar.zst.age`, with
/// anything but ASCII letters, digits, `.` and `-` in the user ID as `_`.
pub(crate) fn file_name(user_id: &UserId, time: &jiff::ZonedDateTime) -> String {
    let user: String = format!("{}_{}", user_id.localpart(), user_id.server_name())
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    format!(
        "mn-export-{user}-{}.tar.zst.age",
        time.strftime("%Y%m%d-%H%M%S")
    )
}

const HEADER_FILE: &str = "archive.json";
const ROOM_KEYS_FILE: &str = "room_keys.json";
const ROOMS_DIR: &str = "rooms/";
const MEDIA_DIR: &str = "media/";

#[derive(Serialize, Deserialize)]
pub(crate) struct ArchivedRoom {
    pub(crate) room_id: OwnedRoomId,
    pub(crate) name: Option<String>,
    pub(crate) display_name: String,
    pub(crate) topic: Option<String>,
    pub(crate) is_direct: bool,
    pub(crate) is_encrypted: bool,
    /// The display names of the members, also of those who left.
    pub(crate) members: BTreeMap<String, Option<String>>,
    /// The `m.room.avatar` content (`url`, `info`) of a group room; its
    /// file is in `media` unless exported without files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) avatar: Option<Value>,
    /// The rooms this one was upgraded from, newest first; `events` starts
    /// with their history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) predecessors: Vec<OwnedRoomId>,
    /// Whether `events` holds the whole history, i.e. neither `--limit` nor
    /// a failing server cut it short, and no room it was upgraded from is
    /// missing, as the account cannot read it or another room has it.
    pub(crate) complete: bool,
    /// What the server failed to deliver, also keys and members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<String>,
    /// The timeline, oldest first, decrypted where the keys were there.
    pub(crate) events: Vec<Value>,
}

impl Archive {
    pub(crate) fn new(user_id: OwnedUserId) -> Self {
        Self {
            format: FORMAT.to_owned(),
            version: VERSION,
            user_id,
            exported_at: jiff::Timestamp::now().to_string(),
            rooms: Vec::new(),
            media: BTreeMap::new(),
            room_keys: Vec::new(),
        }
    }

    /// Pack, compress and encrypt the archive with `passphrase` into `path`
    /// (mode 0600). An existing file is only replaced with `force`, and only
    /// once the new one is complete.
    pub(crate) fn write(&self, path: &Path, passphrase: &str, force: bool) -> anyhow::Result<()> {
        if !force && path.exists() {
            bail!("{} exists; pass --force to replace it", path.display());
        }
        // Not named after the PID: that may be the same in the next run, e.g. in
        // a container, and the file of a killed run would be in the way.
        let suffix = &random_passphrase()[..8];
        let tmp = path.with_extension(format!("tmp.{suffix}"));
        let result = (|| -> anyhow::Result<()> {
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            let encryptor =
                age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_owned()));
            let mut writer = encryptor.wrap_output(BufWriter::new(file))?;
            let mut encoder = zstd::Encoder::new(&mut writer, 0)?;
            self.pack(&mut encoder)?;
            encoder.finish()?;
            let mut file = writer.finish()?;
            file.flush()?;
            file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            fs::rename(&tmp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.with_context(|| format!("cannot write {}", path.display()))
    }

    fn pack(&self, writer: impl Write) -> anyhow::Result<()> {
        let mtime = u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or_default();
        let mut tar = tar::Builder::new(writer);
        let mut append = |path: &str, data: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o600);
            header.set_mtime(mtime);
            tar.append_data(&mut header, path, data)
        };
        append(HEADER_FILE, &serde_json::to_vec_pretty(&Header::new(self))?)?;
        for room in &self.rooms {
            append(&room_file(&room.room_id), &serde_json::to_vec(room)?)?;
        }
        append(ROOM_KEYS_FILE, &serde_json::to_vec(&self.room_keys)?)?;
        for (uri, data) in &self.media {
            let (server, id) = <&MxcUri>::from(uri.as_str())
                .parts()
                .with_context(|| format!("invalid media URI {uri}"))?;
            append(&format!("{MEDIA_DIR}{server}/{id}"), data)?;
        }
        tar.into_inner()?;
        Ok(())
    }

    pub(crate) fn read(path: &Path, passphrase: &str) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let decryptor = age::Decryptor::new_buffered(BufReader::new(file))
            .with_context(|| format!("{} is not an age file", path.display()))?;
        anyhow::ensure!(
            decryptor.is_scrypt(),
            "{} is not encrypted with a passphrase",
            path.display()
        );
        let identity = age::scrypt::Identity::new(SecretString::from(passphrase.to_owned()));
        let reader = decryptor
            .decrypt(std::iter::once(&identity as &dyn age::Identity))
            .context("cannot decrypt the archive (wrong passphrase, or a damaged file?)")?;
        let decoder = zstd::Decoder::new(reader)?;
        Self::unpack(decoder).with_context(|| format!("{} is no readable archive", path.display()))
    }

    fn unpack(reader: impl Read) -> anyhow::Result<Self> {
        let mut tar = tar::Archive::new(reader);
        let mut entries = tar.entries()?;
        let mut header = entries.next().context("the archive is empty")??;
        anyhow::ensure!(
            &*header.path()? == Path::new(HEADER_FILE),
            "{HEADER_FILE} does not come first"
        );
        let mut archive: Self = serde_json::from_reader(BufReader::new(&mut header))
            .with_context(|| format!("cannot read {HEADER_FILE}"))?;
        anyhow::ensure!(
            archive.format == FORMAT && archive.version == VERSION,
            "it is a {} version {} file, not a {FORMAT} version {VERSION}",
            archive.format,
            archive.version,
        );
        for entry in entries {
            let mut entry = entry?;
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                continue;
            }
            let path = entry.path()?;
            let path = path
                .to_str()
                .context("a file name is not UTF-8")?
                .to_owned();
            anyhow::ensure!(kind.is_file(), "{path} is not a regular file");
            if path.starts_with(ROOMS_DIR) {
                let room = serde_json::from_reader(BufReader::new(&mut entry))
                    .with_context(|| format!("cannot read {path}"))?;
                archive.rooms.push(room);
            } else if path == ROOM_KEYS_FILE {
                archive.room_keys = serde_json::from_reader(BufReader::new(&mut entry))
                    .with_context(|| format!("cannot read {path}"))?;
            } else if let Some(media) = path.strip_prefix(MEDIA_DIR) {
                let mut data = Vec::new();
                entry.read_to_end(&mut data)?;
                archive.media.insert(format!("mxc://{media}"), data);
            } else {
                bail!("unexpected file {path}");
            }
        }
        Ok(archive)
    }
}

/// `archive.json`: the archive's own fields and an index of its rooms with
/// their names, for looking into an archive without reading every room. Only
/// written; `mn import` reads the rooms themselves, so older archives
/// without the index work as well.
#[derive(Serialize)]
struct Header<'a> {
    #[serde(flatten)]
    archive: &'a Archive,
    rooms: Vec<IndexEntry<'a>>,
}

#[derive(Serialize)]
struct IndexEntry<'a> {
    room_id: &'a OwnedRoomId,
    /// The name as the exporting account saw it (for a direct chat, the
    /// other person).
    display_name: &'a str,
    name: Option<&'a str>,
    is_direct: bool,
    is_encrypted: bool,
    events: usize,
    /// The rooms it was upgraded from, newest first; their history is in it.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    predecessors: &'a [OwnedRoomId],
    /// The room in the tar.
    file: String,
}

impl<'a> Header<'a> {
    fn new(archive: &'a Archive) -> Self {
        let rooms = archive
            .rooms
            .iter()
            .map(|room| IndexEntry {
                room_id: &room.room_id,
                display_name: &room.display_name,
                name: room.name.as_deref(),
                is_direct: room.is_direct,
                is_encrypted: room.is_encrypted,
                events: room.events.len(),
                predecessors: &room.predecessors,
                file: room_file(&room.room_id),
            })
            .collect();
        Self { archive, rooms }
    }
}

/// The file of a room in the tar. Only for people looking into it; the room
/// ID is in the file.
fn room_file(room_id: &RoomId) -> String {
    format!("{ROOMS_DIR}{}.json", room_id.as_str().replace('/', "_"))
}

/// A key export file for moving room keys in and out of the SDK, which
/// only takes files. In the account's state directory, owner-only and
/// deleted again when dropped; encrypted with a random passphrase anyway.
struct KeyFile {
    path: PathBuf,
}

impl KeyFile {
    fn create(client: &Client) -> anyhow::Result<Self> {
        let user = client.user_id().context("not logged in")?;
        let path = client
            .profile()
            .state_file(Path::new(user.as_str()).join("room-keys.tmp"))?;
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// A random passphrase for a `KeyFile`, 32 letters and digits.
fn random_passphrase() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 32)
}

/// Whether `event` is encrypted and its room key was missing. Without a
/// ciphertext, it is a redacted event.
fn is_undecryptable(event: &Value) -> bool {
    event["type"] == "m.room.encrypted" && event["content"]["ciphertext"].is_string()
}

/// The `msgtype`s of `m.room.message` that carry a file.
const MEDIA_TYPES: [&str; 4] = ["m.image", "m.file", "m.audio", "m.video"];

/// The file an event refers to: its `mxc://` URI and where to fetch it.
fn media_source(event: &Value) -> Option<(String, MediaSource)> {
    match event["type"].as_str()? {
        "m.sticker" => content_media(&event["content"]),
        "m.room.message"
            if MEDIA_TYPES.contains(&event["content"]["msgtype"].as_str().unwrap_or_default()) =>
        {
            content_media(&event["content"])
        }
        _ => None,
    }
}

/// The file the content of a message refers to (`url`, or `file` if it is
/// encrypted), see `media_source`.
fn content_media(content: &Value) -> Option<(String, MediaSource)> {
    let source: MediaSource = serde_json::from_value(content.clone()).ok()?;
    let uri = match &source {
        MediaSource::Plain(uri) => uri.to_string(),
        MediaSource::Encrypted(file) => file.url.to_string(),
    };
    Some((uri, source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_name_is_safe() {
        let time: jiff::ZonedDateTime = "2026-12-15T16:50:30+01:00[Europe/Berlin]".parse().unwrap();
        let user = <&UserId>::try_from("@a/b=c:example.org:8448").unwrap();
        assert_eq!(
            file_name(user, &time),
            "mn-export-a_b_c_example.org_8448-20261215-165030.tar.zst.age"
        );
    }

    #[test]
    fn a_failed_write_leaves_the_old_archive_alone() {
        let dir = std::env::temp_dir().join(format!("mn-archive-{}", random_passphrase()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("a.tar.zst.age");
        let mut archive = Archive::new("@alice:example.org".try_into().unwrap());
        archive.write(&path, "secret", false).unwrap();
        let before = fs::read(&path).unwrap();

        // Fails after a part of the new archive has been written.
        archive.media.insert("not a URI".to_owned(), vec![0]);
        assert!(archive.write(&path, "secret", true).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        archive.media.clear();
        archive.write(&path, "secret", true).unwrap();
        assert!(Archive::read(&path, "secret").is_ok());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pack_and_unpack_round_trip() {
        let mut archive = Archive::new("@alice:example.org".try_into().unwrap());
        for id in ["!a:example.org", "!b/c"] {
            archive.rooms.push(ArchivedRoom {
                room_id: id.try_into().unwrap(),
                name: None,
                display_name: id.to_owned(),
                topic: None,
                is_direct: false,
                is_encrypted: true,
                members: BTreeMap::new(),
                avatar: None,
                predecessors: Vec::new(),
                complete: true,
                errors: Vec::new(),
                events: vec![serde_json::json!({"type": "m.room.message"})],
            });
        }
        archive
            .media
            .insert("mxc://example.org/abc_DEF-1".to_owned(), vec![0, 1, 2]);

        let mut packed = Vec::new();
        archive.pack(&mut packed).unwrap();

        let mut tar = tar::Archive::new(packed.as_slice());
        let header: Value =
            serde_json::from_reader(tar.entries().unwrap().next().unwrap().unwrap()).unwrap();
        assert_eq!(header["rooms"][1]["display_name"], "!b/c");
        assert_eq!(header["rooms"][1]["file"], "rooms/!b_c.json");
        assert_eq!(header["rooms"][1]["events"], 1);
        let unpacked = Archive::unpack(packed.as_slice()).unwrap();

        assert_eq!(unpacked.user_id, archive.user_id);
        let ids: Vec<_> = unpacked.rooms.iter().map(|r| r.room_id.as_str()).collect();
        assert_eq!(ids, ["!a:example.org", "!b/c"]);
        assert_eq!(unpacked.rooms[0].events, archive.rooms[0].events);
        assert_eq!(unpacked.media, archive.media);
        assert!(unpacked.room_keys.is_empty());
    }
}
