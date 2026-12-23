//! `mn export` and `mn import`: the rooms of an account with their history,
//! media and room keys in one passphrase-encrypted file, and that history
//! posted into new rooms by another account (or the same one).
//!
//! The file is a tar of JSON files and the media, compressed with zstd and
//! encrypted with age and a passphrase (scrypt), so it can be unpacked
//! without mn, too: `age -d archive.tar.zst.age | zstd -d | tar x`.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use anyhow::{Context, bail};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId, RoomId, UserId};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::client::Client;
use crate::output::Output;

pub(crate) mod export;
pub(crate) mod import;
pub(crate) mod partial;
mod update;

const FORMAT: &str = "mnotify-archive";
/// Version 2 added `SHA256SUMS`; version 1 is still read.
const VERSION: u32 = 2;

/// The content of an archive file: a tar with `archive.json` (`Header`)
/// first, then `rooms/<room id>.json`, `room_keys.json`,
/// `media/<server>/<media id>` and `SHA256SUMS`.
#[derive(Deserialize)]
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
    format!(
        "{}{}{EXTENSION}",
        file_name_prefix(user_id),
        time.strftime("%Y%m%d-%H%M%S")
    )
}

fn file_name_prefix(user_id: &UserId) -> String {
    let user: String = format!("{}_{}", user_id.localpart(), user_id.server_name())
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    format!("mn-export-{user}-")
}

const EXTENSION: &str = ".tar.zst.age";
const HEADER_FILE: &str = "archive.json";
const ROOM_KEYS_FILE: &str = "room_keys.json";
const ROOMS_DIR: &str = "rooms/";
const MEDIA_DIR: &str = "media/";
/// The SHA-256 hashes of all other files, in the format of `sha256sum`.
const SUMS_FILE: &str = "SHA256SUMS";

#[derive(Serialize, Deserialize)]
pub(crate) struct ArchivedRoom {
    pub(crate) room_id: OwnedRoomId,
    pub(crate) name: Option<String>,
    pub(crate) display_name: String,
    pub(crate) topic: Option<String>,
    pub(crate) is_direct: bool,
    /// Also if only a room it was upgraded from was.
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

impl ArchivedRoom {
    /// Whether messages in `events` were encrypted. Archives from before
    /// `is_encrypted` covered the predecessors only tell by their events.
    pub(crate) fn was_encrypted(&self) -> bool {
        self.is_encrypted
            || self.events.iter().any(|e| {
                e["type"] == "m.room.encrypted"
                    || (e["type"] == "m.room.encryption" && e["state_key"] == "")
            })
    }
}

impl Archive {
    pub(crate) fn read(path: &Path, passphrase: &str) -> anyhow::Result<Self> {
        Self::unpack(open_archive(path, passphrase)?, true)
            .with_context(|| format!("{} is no readable archive", path.display()))
    }

    /// Without the data of the files: `media` only has their URIs.
    fn read_without_media(path: &Path, passphrase: &str) -> anyhow::Result<Self> {
        Self::unpack(open_archive(path, passphrase)?, false)
            .with_context(|| format!("{} is no readable archive", path.display()))
    }

    fn unpack(reader: impl Read, media_data: bool) -> anyhow::Result<Self> {
        let mut rooms = Vec::new();
        let mut room_keys = Vec::new();
        let mut media = BTreeMap::new();
        let header = walk(reader, |file, reader| {
            match file {
                ArchiveFile::Room => rooms.push(serde_json::from_reader(BufReader::new(reader))?),
                ArchiveFile::RoomKeys => {
                    room_keys = serde_json::from_reader(BufReader::new(reader))?;
                }
                ArchiveFile::Media(uri) => {
                    let mut data = Vec::new();
                    if media_data {
                        reader.read_to_end(&mut data)?;
                    }
                    media.insert(uri, data);
                }
            }
            Ok(())
        })?;
        Ok(Self {
            rooms,
            media,
            room_keys,
            ..header
        })
    }
}

/// Decrypt and decompress the file `path`, encrypted with a passphrase.
fn open_archive(path: &Path, passphrase: &str) -> anyhow::Result<impl Read + use<>> {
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
    Ok(zstd::Decoder::new(reader)?)
}

/// A file in the tar, besides `archive.json` and `SHA256SUMS`.
enum ArchiveFile {
    Room,
    RoomKeys,
    /// With its `mxc://` URI.
    Media(String),
}

/// Go through all files of the unencrypted tar and check their hashes.
/// Returns what `archive.json` says.
fn walk(
    reader: impl Read,
    mut visit: impl FnMut(ArchiveFile, &mut dyn Read) -> anyhow::Result<()>,
) -> anyhow::Result<Archive> {
    let mut tar = tar::Archive::new(reader);
    let mut archive: Option<Archive> = None;
    let mut hashes = HashMap::new();
    let mut checked = false;
    for entry in tar.entries()? {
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
        anyhow::ensure!(!checked, "{path} comes after {SUMS_FILE}");
        if path == SUMS_FILE {
            let mut sums = String::new();
            entry.read_to_string(&mut sums)?;
            check_sums(&sums, &hashes)?;
            checked = true;
            continue;
        }
        let mut data = Hashed::new(entry);
        if archive.is_none() {
            anyhow::ensure!(path == HEADER_FILE, "{HEADER_FILE} does not come first");
            let header: Archive = serde_json::from_reader(BufReader::new(&mut data))
                .with_context(|| format!("cannot read {HEADER_FILE}"))?;
            anyhow::ensure!(
                header.format == FORMAT && (1..=VERSION).contains(&header.version),
                "it is a {} version {} file, not a {FORMAT} up to version {VERSION}",
                header.format,
                header.version,
            );
            archive = Some(header);
        } else {
            let file = if path.starts_with(ROOMS_DIR) {
                ArchiveFile::Room
            } else if path == ROOM_KEYS_FILE {
                ArchiveFile::RoomKeys
            } else if let Some(media) = path.strip_prefix(MEDIA_DIR) {
                ArchiveFile::Media(format!("mxc://{media}"))
            } else {
                bail!("unexpected file {path}");
            };
            visit(file, &mut data).with_context(|| format!("cannot read {path}"))?;
        }
        io::copy(&mut data, &mut io::sink())?;
        hashes.insert(path, data.sum());
    }
    // To the very end: age only notices there that a file was cut short.
    io::copy(&mut tar.into_inner(), &mut io::sink())?;
    let archive = archive.context("the archive is empty")?;
    anyhow::ensure!(checked || archive.version < 2, "{SUMS_FILE} is missing");
    Ok(archive)
}

/// Compare the content of `SHA256SUMS` with the `hashes` of the files.
fn check_sums(sums: &str, hashes: &HashMap<String, String>) -> anyhow::Result<()> {
    let mut listed = 0;
    for line in sums.lines() {
        let (sum, path) = line
            .split_once("  ")
            .with_context(|| format!("invalid line in {SUMS_FILE}: {line}"))?;
        match hashes.get(path) {
            Some(hash) if hash == sum => listed += 1,
            Some(_) => bail!("{path} is damaged: its hash is not the one in {SUMS_FILE}"),
            None => bail!("{path} is missing"),
        }
    }
    anyhow::ensure!(
        listed == hashes.len(),
        "{} files are not in {SUMS_FILE}",
        hashes.len().abs_diff(listed)
    );
    Ok(())
}

/// Hashes what is read through it.
struct Hashed<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> Hashed<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// The SHA-256 of what was read, in hexadecimal.
    fn sum(self) -> String {
        self.hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

impl<R: Read> Read for Hashed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

/// The result of `mn import --check`.
#[derive(Serialize)]
pub(crate) struct CheckReport {
    user_id: OwnedUserId,
    exported_at: String,
    /// Whether the archive has hashes; those of version 1 have none.
    hashes: bool,
    rooms: usize,
    /// Rooms the export could not get in full, see `ArchivedRoom::complete`.
    incomplete_rooms: usize,
    events: usize,
    files: usize,
    room_keys: usize,
}

impl Output for CheckReport {
    fn human(&self) -> String {
        format!(
            "OK: archive of {}, exported at {}\n\
             {} rooms ({} incomplete), {} events, {} files, {} room keys\n{}",
            self.user_id,
            self.exported_at,
            self.rooms,
            self.incomplete_rooms,
            self.events,
            self.files,
            self.room_keys,
            if self.hashes {
                "the encryption and all SHA-256 hashes are intact"
            } else {
                "the encryption is intact; the archive is from an older mn and has no hashes"
            }
        )
    }
}

/// Read all of the archive `path` and check that it is intact. Holds only one
/// room at a time in memory.
pub(crate) fn check(path: &Path, passphrase: &str) -> anyhow::Result<CheckReport> {
    let (mut rooms, mut incomplete_rooms, mut events) = (0, 0, 0);
    let (mut files, mut room_keys) = (0, 0);
    let archive = walk(open_archive(path, passphrase)?, |file, reader| {
        match file {
            ArchiveFile::Room => {
                let room: ArchivedRoom = serde_json::from_reader(BufReader::new(reader))?;
                rooms += 1;
                incomplete_rooms += usize::from(!room.complete || !room.errors.is_empty());
                events += room.events.len();
            }
            ArchiveFile::RoomKeys => {
                let keys: Vec<ExportedRoomKey> = serde_json::from_reader(BufReader::new(reader))?;
                room_keys = keys.len();
            }
            ArchiveFile::Media(_) => files += 1,
        }
        Ok(())
    })
    .with_context(|| format!("{} is damaged", path.display()))?;
    Ok(CheckReport {
        user_id: archive.user_id,
        exported_at: archive.exported_at,
        hashes: archive.version >= 2,
        rooms,
        incomplete_rooms,
        events,
        files,
        room_keys,
    })
}

/// `archive.json`: what the archive is and an index of its rooms with their
/// names, for looking into an archive without reading every room. `mn import`
/// reads the rooms themselves, so older archives without the index work as
/// well.
#[derive(Serialize)]
struct Header {
    format: &'static str,
    version: u32,
    user_id: OwnedUserId,
    exported_at: String,
    rooms: Vec<IndexEntry>,
}

impl Header {
    fn new(user_id: OwnedUserId, exported_at: String, rooms: Vec<IndexEntry>) -> Self {
        Self {
            format: FORMAT,
            version: VERSION,
            user_id,
            exported_at,
            rooms,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct IndexEntry {
    room_id: OwnedRoomId,
    /// The name as the exporting account saw it (for a direct chat, the
    /// other person).
    display_name: String,
    name: Option<String>,
    is_direct: bool,
    is_encrypted: bool,
    events: usize,
    /// The rooms it was upgraded from, newest first; their history is in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    predecessors: Vec<OwnedRoomId>,
    /// The room in the tar.
    file: String,
}

impl IndexEntry {
    fn new(room: &ArchivedRoom) -> Self {
        Self {
            room_id: room.room_id.clone(),
            display_name: room.display_name.clone(),
            name: room.name.clone(),
            is_direct: room.is_direct,
            is_encrypted: room.is_encrypted,
            events: room.events.len(),
            predecessors: room.predecessors.clone(),
            file: room_file(&room.room_id),
        }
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
    use std::collections::HashSet;

    use super::export::RoomReport;
    use super::partial::{Content, Job, Partial, RoomPart};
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

    /// A directory with an export of `!a:example.org` and `!b/c`, the first
    /// with a file, before it is put together.
    fn exported() -> (tempfile::TempDir, PathBuf, Partial, Vec<RoomPart>) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.tar.zst.age");
        let (mut partial, states) = Partial::open(&file, job(), "secret").unwrap();
        assert!(states.is_empty());
        for id in ["!a:example.org", "!b/c"] {
            let mut files = partial.files();
            if id == "!a:example.org" {
                files.add(URI.to_owned(), b"plain file").unwrap();
            }
            let downloaded = files.finish().unwrap();
            let room = room(id);
            let state = RoomPart {
                report: RoomReport::for_test(&room),
                index: IndexEntry::new(&room),
                media: update::media_uris(std::slice::from_ref(&room)),
                downloaded,
                left_out: Vec::new(),
            };
            partial.add_room(&room, &state).unwrap();
        }
        let (partial, states) = Partial::open(&file, job(), "secret").unwrap();
        (dir, file, partial, states)
    }

    const URI: &str = "mxc://example.org/abc_DEF-1";

    fn job() -> Job {
        Job {
            user_id: "@alice:example.org".try_into().unwrap(),
            rooms: Vec::new(),
            limit: None,
            keys: true,
            media: true,
            updates: None,
        }
    }

    fn room(id: &str) -> ArchivedRoom {
        ArchivedRoom {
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
            events: vec![
                serde_json::json!({"type": "m.room.message", "content": {"body": "plain text"}}),
            ],
        }
    }

    fn content(states: Vec<RoomPart>, replace: bool) -> Content<'static> {
        Content {
            header: Header::new(
                "@alice:example.org".try_into().unwrap(),
                "2026-12-21T12:00:00Z".to_owned(),
                states.into_iter().map(|s| s.index).collect(),
            ),
            kept: Vec::new(),
            room_keys: &[],
            media: HashSet::from([URI.to_owned()]),
            downloaded: HashSet::from([URI.to_owned()]),
            update: false,
            replace,
        }
    }

    fn files_in(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    #[test]
    fn an_export_is_put_together_from_its_parts() {
        let (dir, file, partial, states) = exported();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].downloaded, [URI]);
        partial
            .assemble(&file, "secret", content(states, false))
            .unwrap();
        // The parts are gone.
        assert_eq!(files_in(dir.path()), std::slice::from_ref(&file));

        let mut tar = tar::Archive::new(open_archive(&file, "secret").unwrap());
        let header: Value =
            serde_json::from_reader(tar.entries().unwrap().next().unwrap().unwrap()).unwrap();
        assert_eq!(header["rooms"][1]["display_name"], "!b/c");
        assert_eq!(header["rooms"][1]["file"], "rooms/!b_c.json");
        assert_eq!(header["rooms"][1]["events"], 1);

        let archive = Archive::read(&file, "secret").unwrap();
        assert_eq!(archive.user_id, "@alice:example.org");
        let ids: Vec<_> = archive.rooms.iter().map(|r| r.room_id.as_str()).collect();
        assert_eq!(ids, ["!a:example.org", "!b/c"]);
        assert_eq!(archive.rooms[0].events, room("!a:example.org").events);
        assert_eq!(archive.media[URI], b"plain file");
        assert!(archive.room_keys.is_empty());

        let report = check(&file, "secret").unwrap();
        assert!(report.hashes);
        assert_eq!((report.rooms, report.events, report.files), (2, 2, 1));
    }

    #[test]
    fn the_parts_are_encrypted_and_private() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, file, mut partial, _) = exported();
        // Also those still being written.
        let mut files = partial.files();
        files.add(URI.to_owned(), b"plain file").unwrap();
        let parts = files_in(&partial::dir_of(&file));
        // The job, two rooms, and the files of the first and of the next one.
        assert_eq!(parts.len(), 5);
        for part in parts {
            assert_eq!(
                fs::metadata(&part).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert!(!part.to_str().unwrap().contains("example.org"));
            // The header may still be in the buffer of an unfinished one.
            let data = fs::read(&part).unwrap();
            assert!(data.is_empty() || data.starts_with(b"age-encryption.org/v1\n"));
        }
        let dir = fs::metadata(partial::dir_of(&file)).unwrap();
        assert_eq!(dir.permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn only_the_same_export_goes_on() {
        let (_dir, file, _, _) = exported();
        assert!(Partial::open(&file, job(), "wrong").is_err());
        let other = Job {
            limit: Some(1),
            ..job()
        };
        let error = Partial::open(&file, other, "secret").err().unwrap();
        assert!(format!("{error:#}").contains("other options"));
    }

    #[test]
    fn files_of_an_interrupted_room_are_not_downloaded_again() {
        const OTHER: &str = "mxc://example.org/other";
        let (_dir, file, mut partial, _) = exported();
        let mut files = partial.files();
        files.add(OTHER.to_owned(), b"x").unwrap();
        // Complete, but the room is not; and one more that is not.
        files.finish().unwrap();
        let tmp = partial::dir_of(&file).join("00003.00002.media.age.tmp");
        fs::write(&tmp, "x").unwrap();

        let (mut partial, states) = Partial::open(&file, job(), "secret").unwrap();
        assert_eq!(states.len(), 2);
        assert!(!tmp.exists());
        let mut files = partial.files();
        assert!(files.take_leftover(OTHER));
        assert!(files.has(OTHER));
        assert!(!files.take_leftover(OTHER));
        files.add("mxc://example.org/new".to_owned(), b"y").unwrap();
        assert_eq!(files.finish().unwrap().len(), 2);
        assert_eq!(files_in(&partial::dir_of(&file)).len(), 6);
    }

    #[test]
    fn an_interrupted_export_is_found_by_its_default_name() {
        let dir = tempfile::tempdir().unwrap();
        let alice = <&UserId>::try_from("@alice:example.org").unwrap();
        assert!(partial::unfinished(dir.path(), alice).is_none());
        let file = dir.path().join(file_name(
            alice,
            &"2026-12-15T16:50:30+01:00[Europe/Berlin]".parse().unwrap(),
        ));
        Partial::open(&file, job(), "secret").unwrap();
        assert_eq!(partial::unfinished(dir.path(), alice).unwrap(), file);
        let bob = <&UserId>::try_from("@bob:example.org").unwrap();
        assert!(partial::unfinished(dir.path(), bob).is_none());
    }

    #[test]
    fn a_failed_write_leaves_the_old_archive_and_the_parts_alone() {
        let (dir, file, partial, states) = exported();
        fs::write(&file, "old").unwrap();
        assert!(
            partial
                .assemble(&file, "secret", content(states, false))
                .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert_eq!(files_in(dir.path()).len(), 2);

        let (partial, states) = Partial::open(&file, job(), "secret").unwrap();
        partial
            .assemble(&file, "secret", content(states, true))
            .unwrap();
        assert!(Archive::read(&file, "secret").is_ok());
        assert_eq!(files_in(dir.path()).len(), 1);
    }

    #[test]
    fn a_damaged_archive_is_noticed() {
        let (_dir, file, partial, states) = exported();
        partial
            .assemble(&file, "secret", content(states, false))
            .unwrap();
        let good = fs::read(&file).unwrap();

        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        fs::write(&file, &bad).unwrap();
        assert!(check(&file, "secret").is_err());

        fs::write(&file, &good[..good.len() - 1]).unwrap();
        assert!(check(&file, "secret").is_err());
    }

    /// An unencrypted tar with these files.
    fn tar_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            tar.append_data(&mut header, path, data.as_bytes()).unwrap();
        }
        tar.into_inner().unwrap()
    }

    #[test]
    fn the_hashes_have_to_match_the_files() {
        let header = |version| {
            serde_json::json!({
                "format": FORMAT,
                "version": version,
                "user_id": "@alice:example.org",
                "exported_at": "",
            })
            .to_string()
        };
        let sum = |data: &str| {
            let mut data = Hashed::new(data.as_bytes());
            io::copy(&mut data, &mut io::sink()).unwrap();
            data.sum()
        };
        assert_eq!(
            sum(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let unpack = |files: &[(&str, &str)]| {
            Archive::unpack(tar_of(files).as_slice(), true)
                .map(|_| ())
                .map_err(|e| format!("{e:#}"))
        };

        // Older archives have none.
        let v1 = header(1);
        unpack(&[(HEADER_FILE, &v1), ("media/x/1", "a")]).unwrap();
        let v2 = header(2);
        let header_sum = format!("{}  {HEADER_FILE}\n", sum(&v2));
        let sums = format!("{header_sum}{}  media/x/1\n", sum("a"));
        unpack(&[(HEADER_FILE, &v2), ("media/x/1", "a"), (SUMS_FILE, &sums)]).unwrap();

        let error = |files: &[(&str, &str)]| unpack(files).unwrap_err();
        assert!(error(&[(HEADER_FILE, &v2)]).contains("SHA256SUMS is missing"));
        assert!(
            error(&[(HEADER_FILE, &v2), ("media/x/1", "b"), (SUMS_FILE, &sums)])
                .contains("media/x/1 is damaged")
        );
        assert!(error(&[(HEADER_FILE, &v2), (SUMS_FILE, &sums)]).contains("media/x/1 is missing"));
        assert!(
            error(&[
                (HEADER_FILE, &v2),
                ("media/x/1", "a"),
                (SUMS_FILE, &header_sum)
            ])
            .contains("not in SHA256SUMS")
        );
    }
}
