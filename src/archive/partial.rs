//! The unfinished archive of a running `mn export`: a directory next to the
//! archive with one part per finished room, so that a large account need not
//! fit into memory and an interrupted export can go on.
//!
//! Nothing in it is readable without the archive's passphrase:
//!
//! - `job.age` is encrypted with the passphrase. It says what is exported, and
//!   has a key made for this export only.
//! - `<n>.room.age` and `<n>.<m>.media.age` (tar.zst like the archive) are
//!   encrypted with that key: the messages of a room, and its files, if any. The
//!   passphrase itself would cost a second of scrypt for each of them.
//!
//! A part has its final name only once it is complete, and the room goes last:
//! where it is, the files are, too. Files without their room are from an
//! interrupted run, and are not downloaded again.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use age::pq;
use age::secrecy::{ExposeSecret, SecretString};
use anyhow::{Context, bail};
use matrix_sdk::ruma::{MxcUri, OwnedRoomId, OwnedUserId, UserId};
use matrix_sdk_crypto::olm::ExportedRoomKey;
use serde::{Deserialize, Serialize};

use super::export::RoomReport;
use super::{
    ArchivedRoom, HEADER_FILE, Hashed, Header, IndexEntry, MEDIA_DIR, ROOM_KEYS_FILE, SUMS_FILE,
    open_archive, room_file,
};

const SUFFIX: &str = ".partial";
const JOB_FILE: &str = "job.age";
/// Of files not complete yet.
const TMP_SUFFIX: &str = ".tmp";
/// A media part is complete with this many bytes; an interruption costs at most
/// that much, and the file being downloaded.
const MEDIA_PART_SIZE: usize = 64 * 1024 * 1024;
/// The `RoomPart` in `<n>.room.age`, before the room itself.
const STATE_FILE: &str = "state.json";

/// What an export was asked for; only the same one can go on with its parts.
#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Job {
    pub(super) user_id: OwnedUserId,
    /// Sorted; all joined rooms if empty.
    pub(super) rooms: Vec<OwnedRoomId>,
    pub(super) limit: Option<usize>,
    pub(super) keys: bool,
    pub(super) media: bool,
    /// `exported_at` of the archive to update.
    pub(super) updates: Option<String>,
}

/// The content of `job.age`.
#[derive(Serialize, Deserialize)]
struct Start {
    job: Job,
    started_at: String,
    /// The age identity the parts are encrypted for.
    identity: String,
}

/// What the rest of the export has to know of a finished room.
#[derive(Serialize, Deserialize)]
pub(super) struct RoomPart {
    pub(super) report: RoomReport,
    pub(super) index: IndexEntry,
    /// The files its events and avatar refer to.
    pub(super) media: HashSet<String>,
    /// The files in its media parts.
    pub(super) downloaded: Vec<String>,
    /// Older rooms not exported on their own, as `--limit` cut this one.
    pub(super) left_out: Vec<OwnedRoomId>,
}

pub(super) struct Partial {
    dir: PathBuf,
    identity: pq::Identity,
    pub(super) started_at: String,
    /// How many rooms are finished; their parts count from 1.
    rooms: usize,
    /// The files an interrupted run has downloaded for the next room, and in
    /// how many parts they are.
    leftover: (Vec<String>, usize),
}

/// The directory for the parts of the archive `file`.
pub(crate) fn dir_of(file: &Path) -> PathBuf {
    let mut name = OsString::from(file);
    name.push(SUFFIX);
    name.into()
}

/// The archive in `dir` with a default name that an interrupted export of
/// `user_id` was about to write; the latest if there are several.
pub(crate) fn unfinished(dir: &Path, user_id: &UserId) -> Option<PathBuf> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let prefix = super::file_name_prefix(user_id);
    fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?.strip_suffix(SUFFIX)?;
            // The time has a fixed length; no other user's name fits.
            let time = name.strip_prefix(&prefix)?.strip_suffix(super::EXTENSION)?;
            (time.len() == "YYYYmmdd-HHMMSS".len() && path.join(JOB_FILE).is_file())
                .then(|| path.with_file_name(name))
        })
        .max()
}

/// Whether an interrupted export has left parts of `file`.
pub(crate) fn is_started(file: &Path) -> bool {
    dir_of(file).join(JOB_FILE).exists()
}

impl Partial {
    /// Go on with the parts of `file` if there are any, else start. Also
    /// returns the rooms that are finished.
    pub(super) fn open(
        file: &Path,
        job: Job,
        passphrase: &str,
    ) -> anyhow::Result<(Self, Vec<RoomPart>)> {
        let dir = dir_of(file);
        let result = if is_started(file) {
            Self::resume(&dir, &job, passphrase)
        } else {
            Self::start(&dir, job, passphrase).map(|partial| (partial, Vec::new()))
        };
        result.with_context(|| format!("cannot use {}", dir.display()))
    }

    fn start(dir: &Path, job: Job, passphrase: &str) -> anyhow::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let identity = pq::Identity::generate();
        let start = Start {
            job,
            started_at: jiff::Timestamp::now().to_string(),
            identity: identity.to_string().expose_secret().to_owned(),
        };
        let mut tar = EncryptedTar::create(&dir.join(JOB_FILE), with_passphrase(passphrase))?;
        tar.append(JOB_FILE, &serde_json::to_vec(&start)?)?;
        tar.finish()?;
        Ok(Self {
            dir: dir.to_owned(),
            identity,
            started_at: start.started_at,
            rooms: 0,
            leftover: (Vec::new(), 0),
        })
    }

    fn resume(dir: &Path, job: &Job, passphrase: &str) -> anyhow::Result<(Self, Vec<RoomPart>)> {
        let mut tar = tar::Archive::new(open_archive(&dir.join(JOB_FILE), passphrase)?);
        let start: Start = serde_json::from_reader(first_entry(&mut tar, JOB_FILE)?)?;
        anyhow::ensure!(
            start.job == *job,
            "it is from an interrupted export with other options, or the archive to update \
             has changed since; repeat that export to finish it, or delete the directory \
             to start over"
        );
        let mut partial = Self {
            dir: dir.to_owned(),
            identity: start
                .identity
                .parse()
                .map_err(|e: &str| anyhow::anyhow!("invalid key in {JOB_FILE}: {e}"))?,
            started_at: start.started_at,
            rooms: 0,
            leftover: (Vec::new(), 0),
        };
        let mut states = Vec::new();
        while partial.room_part(partial.rooms + 1).exists() {
            partial.rooms += 1;
            let path = partial.room_part(partial.rooms);
            let mut tar = tar::Archive::new(partial.read_part(&path)?);
            states.push(
                first_entry(&mut tar, STATE_FILE)
                    .and_then(|entry| Ok(serde_json::from_reader(entry)?))
                    .with_context(|| format!("cannot read {}", path.display()))?,
            );
        }
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if path.to_str().is_some_and(|p| p.ends_with(TMP_SUFFIX)) {
                fs::remove_file(path)?;
            }
        }
        for path in partial.media_parts(partial.rooms + 1) {
            for entry in tar::Archive::new(partial.read_part(&path)?).entries()? {
                let entry = entry?;
                let name = entry.path()?;
                let name = name.to_str().and_then(|n| n.strip_prefix(MEDIA_DIR));
                partial
                    .leftover
                    .0
                    .extend(name.map(|name| format!("mxc://{name}")));
            }
            partial.leftover.1 += 1;
        }
        Ok((partial, states))
    }

    fn room_part(&self, n: usize) -> PathBuf {
        self.dir.join(format!("{n:05}.room.age"))
    }

    fn media_part(&self, n: usize, m: usize) -> PathBuf {
        self.dir.join(format!("{n:05}.{m:05}.media.age"))
    }

    /// The media parts of the `n`th room.
    fn media_parts(&self, n: usize) -> impl Iterator<Item = PathBuf> + use<> {
        let dir = self.dir.clone();
        (1..)
            .map(move |m| dir.join(format!("{n:05}.{m:05}.media.age")))
            .take_while(|path| path.exists())
    }

    fn create_part(&self, path: &Path) -> anyhow::Result<EncryptedTar> {
        let recipient = self.identity.to_public();
        let encryptor =
            age::Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))?;
        EncryptedTar::create(path, encryptor)
    }

    fn read_part(&self, path: &Path) -> anyhow::Result<impl Read + use<>> {
        let reader = age::Decryptor::new_buffered(BufReader::new(File::open(path)?))?
            .decrypt(std::iter::once(&self.identity as &dyn age::Identity))
            .with_context(|| format!("cannot decrypt {}", path.display()))?;
        Ok(zstd::Decoder::new(reader)?)
    }

    /// Where the files of the next room go.
    pub(super) fn files(&mut self) -> RoomFiles<'_> {
        let (leftover, parts) = std::mem::take(&mut self.leftover);
        RoomFiles {
            partial: self,
            tar: None,
            size: 0,
            parts,
            leftover,
            downloaded: Vec::new(),
        }
    }

    /// Finish the next room, whose files are complete.
    pub(super) fn add_room(&mut self, room: &ArchivedRoom, state: &RoomPart) -> anyhow::Result<()> {
        let mut tar = self.create_part(&self.room_part(self.rooms + 1))?;
        tar.append(STATE_FILE, &serde_json::to_vec(state)?)?;
        tar.append(&room_file(&room.room_id), &serde_json::to_vec(room)?)?;
        tar.finish()?;
        self.rooms += 1;
        Ok(())
    }

    /// Put the parts together as the archive `file`, and delete them. An
    /// existing one is only replaced once the new one is complete.
    pub(super) fn assemble(
        self,
        file: &Path,
        passphrase: &str,
        content: Content,
    ) -> anyhow::Result<()> {
        let mut out = EncryptedTar::create_at(
            &self.dir.join(format!("archive{TMP_SUFFIX}")),
            file,
            with_passphrase(passphrase),
        )?;
        let paths = |uris: &HashSet<String>| -> anyhow::Result<HashSet<String>> {
            uris.iter().map(|uri| media_file(uri)).collect()
        };
        let media = paths(&content.media)?;
        let downloaded = paths(&content.downloaded)?;
        out.append(HEADER_FILE, &serde_json::to_vec_pretty(&content.header)?)?;
        for n in 1..=self.rooms {
            let path = self.room_part(n);
            let copied = out.copy(self.read_part(&path)?, |name| name != STATE_FILE)?;
            anyhow::ensure!(copied == 1, "{} has no room", path.display());
        }
        for room in content.kept {
            out.append(&room_file(&room.room_id), &serde_json::to_vec(&room)?)?;
        }
        out.append(ROOM_KEYS_FILE, &serde_json::to_vec(content.room_keys)?)?;
        for n in 1..=self.rooms {
            for path in self.media_parts(n) {
                out.copy(self.read_part(&path)?, |name| media.contains(name))?;
            }
        }
        if content.update {
            out.copy(open_archive(file, passphrase)?, |name| {
                media.contains(name) && !downloaded.contains(name)
            })?;
        }
        out.append_sums()?;
        if !content.replace && file.exists() {
            bail!("{} exists; pass --force to replace it", file.display());
        }
        out.finish()?;
        fs::remove_dir_all(&self.dir)
            .with_context(|| format!("cannot delete {}", self.dir.display()))
    }
}

/// What goes into the archive besides the parts.
pub(super) struct Content<'a> {
    pub(super) header: Header,
    /// Rooms of the archive to update that stay as they are.
    pub(super) kept: Vec<ArchivedRoom>,
    pub(super) room_keys: &'a [ExportedRoomKey],
    /// The files the rooms refer to. Others are left out: those of deleted
    /// messages and former avatars.
    pub(super) media: HashSet<String>,
    /// The files in the parts.
    pub(super) downloaded: HashSet<String>,
    /// Whether the archive is to be updated: it has the other files.
    pub(super) update: bool,
    /// Whether an existing archive may be replaced.
    pub(super) replace: bool,
}

/// The files of the room being exported. Each is written as it comes, so only
/// one at a time is in memory.
pub(super) struct RoomFiles<'a> {
    partial: &'a Partial,
    /// The part being written, and how much is in it.
    tar: Option<EncryptedTar>,
    size: usize,
    /// How many parts are complete.
    parts: usize,
    /// What an interrupted run has downloaded and nothing has asked for yet.
    leftover: Vec<String>,
    downloaded: Vec<String>,
}

impl RoomFiles<'_> {
    pub(super) fn has(&self, uri: &str) -> bool {
        self.downloaded.iter().any(|d| d == uri)
    }

    /// Whether an interrupted run has downloaded `uri`; true only once.
    pub(super) fn take_leftover(&mut self, uri: &str) -> bool {
        let Some(i) = self.leftover.iter().position(|l| l == uri) else {
            return false;
        };
        self.downloaded.push(self.leftover.swap_remove(i));
        true
    }

    pub(super) fn add(&mut self, uri: String, data: &[u8]) -> anyhow::Result<()> {
        let tar = match &mut self.tar {
            Some(tar) => tar,
            None => {
                let path = self
                    .partial
                    .media_part(self.partial.rooms + 1, self.parts + 1);
                self.tar.insert(self.partial.create_part(&path)?)
            }
        };
        tar.append(&media_file(&uri)?, data)?;
        self.downloaded.push(uri);
        self.size += data.len();
        if self.size >= MEDIA_PART_SIZE {
            self.finish_part()?;
        }
        Ok(())
    }

    fn finish_part(&mut self) -> anyhow::Result<()> {
        if let Some(tar) = self.tar.take() {
            tar.finish()?;
            self.parts += 1;
            self.size = 0;
        }
        Ok(())
    }

    /// Complete the media parts. Returns what is in them.
    pub(super) fn finish(mut self) -> anyhow::Result<Vec<String>> {
        self.finish_part()?;
        // Another room may need them.
        self.downloaded.append(&mut self.leftover);
        Ok(self.downloaded)
    }
}

/// The path of the file `uri` in the tar.
fn media_file(uri: &str) -> anyhow::Result<String> {
    let (server, id) = <&MxcUri>::from(uri)
        .parts()
        .with_context(|| format!("invalid media URI {uri}"))?;
    Ok(format!("{MEDIA_DIR}{server}/{id}"))
}

fn with_passphrase(passphrase: &str) -> age::Encryptor {
    age::Encryptor::with_user_passphrase(SecretString::from(passphrase.to_owned()))
}

fn tmp_of(path: &Path) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(TMP_SUFFIX);
    name.into()
}

/// The first file in `tar`, which has to be `name`.
pub(super) fn first_entry<'a, R: Read>(
    tar: &'a mut tar::Archive<R>,
    name: &str,
) -> anyhow::Result<impl Read + use<'a, R>> {
    let entry = tar.entries()?.next().context("it is empty")??;
    anyhow::ensure!(
        &*entry.path()? == Path::new(name),
        "{name} does not come first"
    );
    Ok(BufReader::new(entry))
}

/// A tar.zst.age file being written. What reaches the disk is encrypted, also
/// while it has its temporary name; that one is gone if it is not finished.
struct EncryptedTar {
    /// `None` once finished.
    tar: Option<tar::Builder<Encoder>>,
    tmp: PathBuf,
    path: PathBuf,
    mtime: u64,
    /// The content of `SHA256SUMS` for the files so far.
    sums: String,
}

type Encoder = zstd::Encoder<'static, age::stream::StreamWriter<BufWriter<File>>>;

impl EncryptedTar {
    /// Only for files in the directory of the parts.
    fn create(path: &Path, encryptor: age::Encryptor) -> anyhow::Result<Self> {
        Self::create_at(&tmp_of(path), path, encryptor)
    }

    /// Write to `tmp` (mode 0600), which becomes `path` once it is complete.
    fn create_at(tmp: &Path, path: &Path, encryptor: age::Encryptor) -> anyhow::Result<Self> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        let writer = encryptor.wrap_output(BufWriter::new(file))?;
        Ok(Self {
            tar: Some(tar::Builder::new(zstd::Encoder::new(writer, 0)?)),
            tmp: tmp.to_owned(),
            path: path.to_owned(),
            mtime: u64::try_from(jiff::Timestamp::now().as_second()).unwrap_or_default(),
            sums: String::new(),
        })
    }

    fn append(&mut self, name: &str, data: &[u8]) -> anyhow::Result<()> {
        self.append_from(name, data.len() as u64, data)
    }

    fn append_from(&mut self, name: &str, size: u64, data: impl Read) -> anyhow::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_size(size);
        header.set_mode(0o600);
        header.set_mtime(self.mtime);
        let mut data = Hashed::new(data);
        self.tar
            .as_mut()
            .context("the file is finished")?
            .append_data(&mut header, name, &mut data)
            .with_context(|| format!("cannot write {}", self.tmp.display()))?;
        // The format of sha256sum.
        self.sums.push_str(&format!("{}  {name}\n", data.sum()));
        Ok(())
    }

    /// Add the hashes of all files so far.
    fn append_sums(&mut self) -> anyhow::Result<()> {
        let sums = std::mem::take(&mut self.sums);
        self.append(SUMS_FILE, sums.as_bytes())
    }

    /// Take over the files of another tar whose names are `wanted`. Returns
    /// their number.
    fn copy(&mut self, from: impl Read, wanted: impl Fn(&str) -> bool) -> anyhow::Result<usize> {
        let mut copied = 0;
        for entry in tar::Archive::new(from).entries()? {
            let entry = entry?;
            let name = entry.path()?.to_str().map(ToOwned::to_owned);
            if let Some(name) = name.filter(|name| wanted(name)) {
                self.append_from(&name, entry.size(), entry)?;
                copied += 1;
            }
        }
        Ok(copied)
    }

    fn finish(mut self) -> anyhow::Result<()> {
        let tar = self.tar.take().context("the file is finished")?;
        let result = (|| -> anyhow::Result<()> {
            let mut file = tar.into_inner()?.finish()?.finish()?;
            file.flush()?;
            file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            fs::rename(&self.tmp, &self.path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&self.tmp);
        }
        result.with_context(|| format!("cannot write {}", self.path.display()))
    }
}

impl Drop for EncryptedTar {
    fn drop(&mut self) {
        if self.tar.take().is_some() {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}
