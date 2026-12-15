//! `mn export` and `mn import`: the rooms of an account with their history,
//! media and room keys in one passphrase-encrypted file, and that history
//! posted into new rooms by another account (or the same one).
//!
//! The file is JSON, encrypted with age and a passphrase (scrypt), so it can
//! be read without mn, too: `age -d archive.json.age | jq`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use age::secrecy::SecretString;
use anyhow::{Context, bail};
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::serde::Base64;
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::Client;

pub(crate) mod export;
pub(crate) mod import;

const FORMAT: &str = "mnotify-archive";
const VERSION: u32 = 1;

/// The content of an archive file.
#[derive(Serialize, Deserialize)]
pub(crate) struct Archive {
    /// Always `mnotify-archive`.
    format: String,
    version: u32,
    /// The account the archive was exported from.
    pub(crate) user_id: OwnedUserId,
    /// When it was exported (RFC 3339).
    pub(crate) exported_at: String,
    pub(crate) rooms: Vec<ArchivedRoom>,
    /// The decrypted files the events refer to, by their `mxc://` URI.
    #[serde(default)]
    pub(crate) media: BTreeMap<String, Base64>,
    /// The room keys, as in a decrypted Element key export.
    #[serde(default)]
    pub(crate) room_keys: Vec<ExportedRoomKey>,
}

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
    /// Whether `events` goes back as far as the account could see, i.e. no
    /// `--limit` cut it short.
    pub(crate) complete: bool,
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

    /// Encrypt the archive with `passphrase` into `path` (mode 0600). An
    /// existing file is only replaced with `force`, and only once the new
    /// one is complete.
    pub(crate) fn write(&self, path: &Path, passphrase: &str, force: bool) -> anyhow::Result<()> {
        if !force && path.exists() {
            bail!("{} exists; pass --force to replace it", path.display());
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        let result = (|| -> anyhow::Result<()> {
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            let encryptor =
                age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_owned()));
            let mut writer = encryptor.wrap_output(BufWriter::new(file))?;
            serde_json::to_writer(&mut writer, self)?;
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
        let archive: Self = serde_json::from_reader(BufReader::new(reader))
            .with_context(|| format!("{} is no readable archive", path.display()))?;
        anyhow::ensure!(
            archive.format == FORMAT && archive.version == VERSION,
            "{} is a {} version {} file, not a {FORMAT} version {VERSION}",
            path.display(),
            archive.format,
            archive.version,
        );
        Ok(archive)
    }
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

/// A random passphrase for a `KeyFile`.
fn random_passphrase() -> String {
    use rand::distr::{Alphanumeric, SampleString};
    Alphanumeric.sample_string(&mut rand::rng(), 32)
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
