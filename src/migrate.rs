//! `mn migrate`: move an account's rooms to another account, e.g. when the
//! old homeserver is shut down.
//!
//! The old account has to leave its rooms itself while its homeserver still
//! runs: a shut-down server's members stay `join` in the room state forever,
//! and in a DM created with `trusted_private_chat` neither side may kick the
//! other. A room only becomes a two-person DM again once both old accounts
//! are gone. Per room, idempotent and resumable (the progress is kept in a
//! file in the old profile):
//!
//! 1. the old account invites the new one,
//! 2. and raises it to its own power level (impossible once it left),
//! 3. the new account joins via the old account's server,
//! 4. the old account copies its room keys (from its key backup, too) to the
//!    new one, which uploads them to its own key backup,
//! 5. both page through the whole history; the new homeserver backfills it
//!    from the others while paging, and anything it has not fetched by the
//!    time the old server goes away is lost if no other server has it. The
//!    room is verified if the new account sees every event the old one sees
//!    and can decrypt every event the old one can,
//! 6. a DM of the old account is marked as DM of the new one (`m.direct`),
//! 7. the old account leaves, only once the room is verified.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use matrix_sdk::config::SyncSettings;
use matrix_sdk::deserialized_responses::{TimelineEventKind, UnableToDecryptReason};
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::ruma::api::client::membership::invite_user::v3::{
    self as invite_user, InvitationRecipient, InviteUserId,
};
use matrix_sdk::ruma::api::client::membership::joined_members::v3 as joined_members;
use matrix_sdk::ruma::api::client::membership::leave_room::v3 as leave_room;
use matrix_sdk::ruma::events::GlobalAccountDataEventType;
use matrix_sdk::ruma::events::direct::{DirectEventContent, OwnedDirectUserIdentifier};
use matrix_sdk::ruma::events::room::history_visibility::HistoryVisibility;
use matrix_sdk::ruma::events::room::member::MembershipState;
use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
use matrix_sdk::ruma::{Int, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId, int};
use matrix_sdk::{Room, RoomState};
use rand::distr::{Alphanumeric, SampleString};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::client::Client;
use crate::client::sync::Scope;
use crate::output::{self, Output};

/// How often and how long to wait for the invite to reach the new server.
const JOIN_ATTEMPTS: u32 = 30;
const JOIN_RETRY: Duration = Duration::from_secs(2);

/// How often to page through the history of the new account until it has
/// backfilled every event the old account sees.
const VERIFY_ATTEMPTS: u32 = 3;
const VERIFY_RETRY: Duration = Duration::from_secs(3);

/// Events per `/messages` request.
const PAGE_SIZE: u32 = 500;

pub(crate) struct Options {
    /// Only report what would be done.
    pub(crate) dry_run: bool,
    /// Only these rooms; all joined rooms of the old account if empty.
    pub(crate) rooms: Vec<OwnedRoomId>,
    /// Do everything but leave: the old account stays in its rooms.
    pub(crate) keep_old: bool,
    /// Leave even if the new account misses events or keys.
    pub(crate) allow_incomplete: bool,
    /// For catching up on a room the new account just joined.
    pub(crate) sync_settings: SyncSettings,
}

/// The last step completed for a room; the steps run in this order.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Step {
    #[default]
    Pending,
    Invited,
    PowerLevel,
    Joined,
    Verified,
    Direct,
    /// The old account has left; nothing left to do.
    Done,
}

/// What is known about one room, persisted between runs.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(crate) struct RoomProgress {
    pub(crate) step: Step,
    /// Whether the old account had the room in its `m.direct`.
    #[serde(default)]
    pub(crate) direct: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) keys_copied: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) events: Option<usize>,
    /// Events the old account sees and the new one does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) missing_events: Option<usize>,
    /// Events the old account can decrypt and the new one cannot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) undecryptable: Option<usize>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProgressFile {
    rooms: BTreeMap<OwnedRoomId, RoomProgress>,
}

/// The progress of migrating to one new account, in the old profile.
struct Progress {
    path: PathBuf,
    file: ProgressFile,
}

impl Progress {
    fn load(old: &Client, new_user: &UserId) -> anyhow::Result<Self> {
        let path = old
            .profile()
            .state_file(Path::new("migrate").join(format!("{new_user}.json")))?;
        let file = match fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str(&raw)
                .with_context(|| format!("unreadable progress file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProgressFile::default(),
            Err(e) => return Err(e).context(format!("read {}", path.display())),
        };
        Ok(Self { path, file })
    }

    fn get(&self, room_id: &RoomId) -> RoomProgress {
        self.file.rooms.get(room_id).cloned().unwrap_or_default()
    }

    fn save(&mut self, room_id: &RoomId, progress: &RoomProgress) -> anyhow::Result<()> {
        self.file.rooms.insert(room_id.to_owned(), progress.clone());
        let json = serde_json::to_string_pretty(&self.file)?;
        crate::client::session::write_private(&self.path, json.as_bytes())
            .with_context(|| format!("write {}", self.path.display()))
    }
}

/// One line of the report.
#[derive(Debug, Serialize)]
pub(crate) struct RoomReport {
    room_id: OwnedRoomId,
    name: String,
    #[serde(flatten)]
    progress: RoomProgress,
    /// What happened or would happen, and why a room is not done.
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct Report(pub(crate) Vec<RoomReport>);

impl Report {
    /// Rooms that are not done, apart from those kept on purpose.
    pub(crate) fn unfinished(&self, keep_old: bool) -> usize {
        let finished = if keep_old { Step::Direct } else { Step::Done };
        self.0
            .iter()
            .filter(|r| r.error.is_some() || r.progress.step < finished)
            .count()
    }
}

impl Output for Report {
    fn human(&self) -> String {
        let mut table = output::table();
        table.set_header(vec!["NAME", "ROOM ID", "DM", "STEP", "NOTES"]);
        for room in &self.0 {
            let step = serde_json::to_value(room.progress.step)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let mut notes = room.notes.clone();
            if let Some(e) = &room.error {
                notes.push(format!("error: {e}"));
            }
            table.add_row(vec![
                room.name.clone(),
                room.room_id.to_string(),
                output::yes_no(room.progress.direct).into(),
                step,
                notes.join("; "),
            ]);
        }
        table.to_string()
    }
}

/// Migrate the rooms of `old` to `new`, or with `dry_run` only say what
/// would happen. Both clients must be caught up on all rooms.
pub(crate) async fn migrate(old: &Client, new: &Client, opts: &Options) -> anyhow::Result<Report> {
    let old_user = old
        .user_id()
        .context("old account not logged in")?
        .to_owned();
    let new_user = new
        .user_id()
        .context("new account not logged in")?
        .to_owned();
    if old_user == new_user {
        bail!("both profiles are logged in as {old_user}; migrate needs two accounts");
    }

    let new_backup = new.encryption().backups().are_enabled().await;
    if !new_backup && !opts.dry_run {
        bail!(
            "{new_user} has no active key backup; the room keys copied to it would be \
             lost for its other devices. Run `mn -p {} recovery enable` (or `recovery \
             recover` if it has one) first",
            new.profile()
        );
    }
    let old_backup = old.encryption().backups().are_enabled().await;
    if !old_backup {
        warn!(
            "{old_user} has no active key backup on this device; only the room keys \
             this device has are copied"
        );
    }

    let mut progress = Progress::load(old, &new_user)?;
    let old_direct = fetch_direct(old).await?;
    let direct_rooms: HashSet<&RoomId> = old_direct.values().flatten().map(|r| &**r).collect();

    let mut rooms: Vec<Room> = if opts.rooms.is_empty() {
        old.joined_rooms()
    } else {
        opts.rooms
            .iter()
            .map(|id| {
                old.get_room(id)
                    .with_context(|| format!("{old_user} is not in {id}"))
            })
            .collect::<anyhow::Result<_>>()?
    };
    rooms.sort_by(|a, b| a.room_id().cmp(b.room_id()));

    let mut report = Vec::new();
    let mut seen = HashSet::new();
    for room in rooms {
        let room_id = room.room_id().to_owned();
        seen.insert(room_id.clone());
        let mut state = progress.get(&room_id);
        let name = room
            .display_name()
            .await
            .map(|n| n.to_string())
            .unwrap_or_default();

        if state.step == Step::Done {
            // The local state may not know yet that the old account left.
            report.push(RoomReport {
                room_id,
                name,
                progress: state,
                notes: Vec::new(),
                error: None,
            });
            continue;
        }
        if room.state() != RoomState::Joined {
            report.push(RoomReport {
                room_id,
                name,
                progress: state,
                notes: vec![format!("skipped: {old_user} is not joined")],
                error: None,
            });
            continue;
        }
        state.direct = direct_rooms.contains(&*room_id);

        let mut notes = Vec::new();
        let ctx = RoomCtx {
            old,
            new,
            old_user: &old_user,
            new_user: &new_user,
            room: &room,
            opts,
        };
        let result = if opts.dry_run {
            ctx.plan(&state, new_backup, old_backup, &mut notes).await
        } else {
            ctx.run(&mut state, &mut progress, &mut notes).await
        };
        report.push(RoomReport {
            room_id,
            name,
            progress: state,
            notes,
            error: result.err().map(|e| format!("{e:#}")),
        });
    }

    // Rooms of earlier runs the old account has left meanwhile.
    for (room_id, state) in &progress.file.rooms {
        if seen.contains(room_id) || (!opts.rooms.is_empty() && !opts.rooms.contains(room_id)) {
            continue;
        }
        report.push(RoomReport {
            room_id: room_id.clone(),
            name: String::new(),
            progress: state.clone(),
            notes: Vec::new(),
            error: None,
        });
    }

    Ok(Report(report))
}

struct RoomCtx<'a> {
    old: &'a Client,
    new: &'a Client,
    old_user: &'a UserId,
    new_user: &'a UserId,
    room: &'a Room,
    opts: &'a Options,
}

/// The power level the new account gets: the old account's own. A creator
/// in room version 12 has an infinite one, which cannot be given to anyone
/// else; the highest level in the room (at least 100) is the closest.
fn target_power_level(old: UserPowerLevel, highest: Int) -> Int {
    match old {
        UserPowerLevel::Int(level) => level,
        UserPowerLevel::Infinite => highest.max(int!(100)),
        _ => highest.max(int!(100)),
    }
}

impl RoomCtx<'_> {
    fn room_id(&self) -> &RoomId {
        self.room.room_id()
    }

    async fn new_membership(&self) -> anyhow::Result<Option<MembershipState>> {
        Ok(self
            .room
            .get_member(self.new_user)
            .await?
            .map(|m| m.membership().clone()))
    }

    /// The power level change step 2 makes: `Some(level)` if it needs one.
    async fn power_level_change(&self) -> anyhow::Result<Option<(Int, bool)>> {
        let levels = self.room.power_levels().await?;
        let target = target_power_level(levels.for_user(self.old_user), levels.max());
        if levels.for_user(self.new_user) >= UserPowerLevel::Int(target) {
            return Ok(None);
        }
        let allowed = levels.user_can_change_user_power_level(self.old_user, self.new_user);
        Ok(Some((target, allowed)))
    }

    /// `--dry-run`: what `run` would do in this room, without doing it.
    async fn plan(
        &self,
        state: &RoomProgress,
        new_backup: bool,
        old_backup: bool,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        if state.step < Step::Invited {
            match self.new_membership().await? {
                Some(MembershipState::Join) => notes.push("already joined".into()),
                Some(MembershipState::Invite) => notes.push("already invited".into()),
                Some(MembershipState::Ban) => {
                    notes.push(format!("blocked: {} is banned", self.new_user))
                }
                _ => {
                    let levels = self.room.power_levels().await?;
                    if levels.user_can_invite(self.old_user) {
                        notes.push("invite".into());
                    } else {
                        notes.push(format!("blocked: {} may not invite", self.old_user));
                    }
                }
            }
        }
        if state.step < Step::PowerLevel {
            match self.power_level_change().await? {
                Some((level, true)) => notes.push(format!("raise power level to {level}")),
                Some((level, false)) => notes.push(format!(
                    "warning: cannot raise power level to {level}, {} lacks the permission",
                    self.old_user
                )),
                None => {}
            }
        }
        if self.room.latest_encryption_state().await?.is_encrypted() {
            notes.push("copy room keys".into());
            if !old_backup {
                notes.push(format!("warning: {} has no key backup here", self.old_user));
            }
            if !new_backup {
                notes.push(format!("blocked: {} has no key backup", self.new_user));
            }
        }
        match self.room.history_visibility_or_default() {
            HistoryVisibility::Joined | HistoryVisibility::Invited => notes.push(
                "warning: history visibility hides the history before the invite from \
                 the new account; leaving needs --allow-incomplete"
                    .into(),
            ),
            _ => {}
        }
        if state.direct {
            notes.push("mark as DM".into());
        }
        if !self.opts.keep_old {
            notes.push("leave after verification".into());
        }
        Ok(())
    }

    async fn run(
        &self,
        state: &mut RoomProgress,
        progress: &mut Progress,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        let room_id = self.room_id().to_owned();
        let mut advance = |state: &mut RoomProgress, step: Step| -> anyhow::Result<()> {
            state.step = state.step.max(step);
            progress.save(&room_id, state)
        };

        if state.step < Step::Invited {
            self.invite(notes).await?;
            advance(state, Step::Invited)?;
        }
        if state.step < Step::PowerLevel {
            self.raise_power_level(notes).await?;
            advance(state, Step::PowerLevel)?;
        }
        let new_room = self.join().await?;
        // Before the keys are imported: the import judges each key's sender
        // by the devices and cross-signing known at that moment, and does
        // not look again once they are known. Catching up on the room makes
        // the new account fetch those of all members.
        self.new
            .catch_up(
                Scope::Room(new_room.room_id()),
                self.opts.sync_settings.clone(),
            )
            .await
            .context("cannot catch up on the room as the new account")?;
        if state.step < Step::Joined {
            advance(state, Step::Joined)?;
        }
        if state.step < Step::Verified {
            let verified = self.copy_keys_and_verify(&new_room, state, notes).await;
            // Keep the counts even if the room did not pass.
            let step = state.step;
            advance(state, step)?;
            if !verified? {
                if !self.opts.allow_incomplete {
                    bail!("not verified, the old account stays; run again later");
                }
                notes.push("incomplete, leaving anyway (--allow-incomplete)".into());
            }
            advance(state, Step::Verified)?;
        }
        if state.step < Step::Direct {
            if state.direct {
                let changed = sync_direct_targets(self.new, &new_room, self.old_user).await?;
                if changed.is_some() {
                    notes.push("marked as DM".into());
                }
            }
            advance(state, Step::Direct)?;
        }
        if !self.opts.keep_old {
            let request = leave_room::Request::new(room_id.clone());
            self.old
                .send(request)
                .await
                .with_context(|| format!("{} cannot leave", self.old_user))?;
            notes.push(format!("{} left", self.old_user));
            advance(state, Step::Done)?;
        }
        Ok(())
    }

    /// Step 1. An invite is always sent, even if the room is public: room
    /// version 12 room IDs carry no server name, so the invite is how the
    /// new server learns where to join.
    async fn invite(&self, notes: &mut Vec<String>) -> anyhow::Result<()> {
        match self.new_membership().await? {
            Some(MembershipState::Join | MembershipState::Invite) => return Ok(()),
            Some(MembershipState::Ban) => bail!("{} is banned from the room", self.new_user),
            _ => {}
        }
        // Not `Room::invite_user_by_id`: it also shares the room history
        // (MSC4268), which fails on its own terms and covers only part of
        // the keys; step 4 copies all of them.
        let recipient = InvitationRecipient::UserId(InviteUserId::new(self.new_user.to_owned()));
        let request = invite_user::Request::new(self.room_id().to_owned(), recipient);
        self.old
            .send(request)
            .await
            .with_context(|| format!("{} cannot invite {}", self.old_user, self.new_user))?;
        notes.push("invited".into());
        Ok(())
    }

    /// Step 2. Not fatal if the old account may not do it.
    async fn raise_power_level(&self, notes: &mut Vec<String>) -> anyhow::Result<()> {
        match self.power_level_change().await? {
            None => {}
            Some((level, true)) => {
                self.room
                    .update_power_levels(vec![(self.new_user, level)])
                    .await
                    .context("cannot raise the power level")?;
                notes.push(format!("power level {level}"));
            }
            Some((level, false)) => notes.push(format!(
                "warning: power level not raised to {level}, {} lacks the permission",
                self.old_user
            )),
        }
        Ok(())
    }

    /// Step 3, also when already joined: returns the room of the new account.
    async fn join(&self) -> anyhow::Result<Room> {
        if let Some(room) = self.new.get_room(self.room_id())
            && room.state() == RoomState::Joined
        {
            return Ok(room);
        }
        // Via the old account's server: the new one may not know the room.
        let via = [self.old_user.server_name().to_owned()];
        let mut attempt = 1;
        loop {
            match self
                .new
                .join_room_by_id_or_alias(self.room_id().into(), &via)
                .await
            {
                Ok(room) => return Ok(room),
                // The invite may not have reached the new server yet.
                Err(e) if attempt < JOIN_ATTEMPTS => {
                    info!("{} cannot join yet ({e}), retrying", self.new_user);
                    attempt += 1;
                    tokio::time::sleep(JOIN_RETRY).await;
                }
                Err(e) => {
                    return Err(e).context(format!("{} cannot join", self.new_user));
                }
            }
        }
    }

    /// Steps 4 and 5; whether the room passed.
    async fn copy_keys_and_verify(
        &self,
        new_room: &Room,
        state: &mut RoomProgress,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<bool> {
        if self.room.latest_encryption_state().await?.is_encrypted() {
            let copied = self.copy_keys().await?;
            state.keys_copied = Some(copied);
            notes.push(format!("{copied} room keys copied"));
        }

        let old_history = History::fetch(self.room).await?;
        let mut attempt = 1;
        let (missing, undecryptable) = loop {
            let new_history = History::fetch(new_room).await?;
            let missing = old_history.ids.difference(&new_history.ids).count();
            // Lacking the key, not trust: whether a key's sender is trusted
            // enough is up to the client (mn is strict, see `Client::new`).
            let undecryptable = old_history
                .decrypted
                .intersection(&new_history.missing_key)
                .count();
            if (missing == 0 && undecryptable == 0) || attempt == VERIFY_ATTEMPTS {
                break (missing, undecryptable);
            }
            // The new server may still be backfilling.
            attempt += 1;
            tokio::time::sleep(VERIFY_RETRY).await;
        };
        state.events = Some(old_history.ids.len());
        state.missing_events = Some(missing);
        state.undecryptable = Some(undecryptable);

        if missing > 0 {
            notes.push(format!(
                "{missing} of {} events missing for the new account",
                old_history.ids.len()
            ));
        }
        if undecryptable > 0 {
            notes.push(format!(
                "{undecryptable} events the new account cannot decrypt"
            ));
        }
        if missing == 0 && undecryptable == 0 {
            notes.push(format!("{} events verified", old_history.ids.len()));
        }
        Ok(missing == 0 && undecryptable == 0)
    }

    /// Step 4: export the room's keys of the old account (after fetching
    /// them from its key backup) and import them into the new one, which
    /// uploads them to its key backup. Returns the number of keys.
    async fn copy_keys(&self) -> anyhow::Result<usize> {
        let backups = self.old.encryption().backups();
        if backups.are_enabled().await {
            backups
                .download_room_keys_for_room(self.room_id())
                .await
                .context("cannot download the room keys from the old key backup")?;
        }

        let file = ExportFile::create(self.old)?;
        let passphrase = Alphanumeric.sample_string(&mut rand::rng(), 32);
        let room_id = self.room_id().to_owned();
        let mut exported = 0;
        self.old
            .encryption()
            .export_room_keys(file.path.clone(), &passphrase, |session| {
                let ours = session.room_id() == room_id;
                exported += usize::from(ours);
                ours
            })
            .await
            .context("cannot export the room keys")?;
        if exported == 0 {
            return Ok(0);
        }
        let imported = self
            .new
            .encryption()
            .import_room_keys(file.path.clone(), &passphrase)
            .await
            .context("cannot import the room keys")?;
        info!(
            "{}: {} of {} room keys new to {}",
            self.room_id(),
            imported.imported_count,
            imported.total_count,
            self.new_user
        );

        // Only now are the keys safe for the new account's other devices.
        self.new
            .encryption()
            .backups()
            .wait_for_steady_state()
            .await
            .context("cannot upload the room keys to the new key backup")?;
        Ok(exported)
    }
}

/// The key export, deleted again when dropped. In the old account's state
/// directory and owner-only, although it is encrypted anyway.
struct ExportFile {
    path: PathBuf,
}

impl ExportFile {
    fn create(old: &Client) -> anyhow::Result<Self> {
        let user = old.user_id().context("not logged in")?;
        let path = old
            .profile()
            .state_file(Path::new(user.as_str()).join("migrate-keys.txt"))?;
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

impl Drop for ExportFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The event IDs of a room's whole history as one account sees it.
struct History {
    ids: HashSet<OwnedEventId>,
    /// Encrypted events this account can decrypt.
    decrypted: HashSet<OwnedEventId>,
    /// Encrypted events this account cannot decrypt for lack of the key.
    missing_key: HashSet<OwnedEventId>,
}

impl History {
    /// Page backwards until the start of the room (or what the history
    /// visibility allows). On the new account's server this is also what
    /// makes it backfill the events from the other servers.
    async fn fetch(room: &Room) -> anyhow::Result<Self> {
        let mut history = Self {
            ids: HashSet::new(),
            decrypted: HashSet::new(),
            missing_key: HashSet::new(),
        };
        let mut from = None;
        loop {
            let mut options = MessagesOptions::backward();
            options.from = from;
            options.limit = PAGE_SIZE.into();
            let page = room
                .messages(options)
                .await
                .with_context(|| format!("cannot page through {}", room.room_id()))?;
            if page.chunk.is_empty() {
                break;
            }
            for event in page.chunk {
                let id = match event.event_id() {
                    Some(id) => id.to_owned(),
                    None => match event.raw().get_field::<OwnedEventId>("event_id") {
                        Ok(Some(id)) => id,
                        _ => continue,
                    },
                };
                match &event.kind {
                    TimelineEventKind::Decrypted(_) => {
                        history.decrypted.insert(id.clone());
                    }
                    TimelineEventKind::UnableToDecrypt { utd_info, .. }
                        if matches!(
                            utd_info.reason,
                            UnableToDecryptReason::MissingMegolmSession { .. }
                                | UnableToDecryptReason::UnknownMegolmMessageIndex
                        ) =>
                    {
                        history.missing_key.insert(id.clone());
                    }
                    _ => {}
                }
                history.ids.insert(id);
            }
            match page.end {
                Some(end) => from = Some(end),
                None => break,
            }
        }
        Ok(history)
    }
}

/// The account's `m.direct`, fresh from the server: the local copy may be
/// stale, sliding sync does not always deliver account data.
async fn fetch_direct(client: &Client) -> anyhow::Result<DirectEventContent> {
    Ok(client
        .account()
        .fetch_account_data(GlobalAccountDataEventType::Direct)
        .await?
        .map(|raw| raw.deserialize_as_unchecked::<DirectEventContent>())
        .transpose()
        .context("unreadable m.direct")?
        .unwrap_or_default())
}

/// Make `targets` exactly the users `room_id` is a DM with in `direct`.
/// Returns whether anything changed.
fn set_direct_targets(
    direct: &mut DirectEventContent,
    room_id: &RoomId,
    targets: &BTreeSet<OwnedUserId>,
) -> bool {
    let mut changed = false;
    for (user, rooms) in direct.iter_mut() {
        let wanted = user
            .as_user_id()
            .is_some_and(|u| targets.iter().any(|t| t == u));
        if !wanted && rooms.iter().any(|r| r == room_id) {
            rooms.retain(|r| r != room_id);
            changed = true;
        }
    }
    direct.retain(|_, rooms| !rooms.is_empty());
    for target in targets {
        let rooms = direct
            .entry(OwnedDirectUserIdentifier::from(target.clone()))
            .or_default();
        if !rooms.iter().any(|r| r == room_id) {
            rooms.push(room_id.to_owned());
            changed = true;
        }
    }
    changed
}

/// The users a DM room is with in `m.direct`.
fn direct_targets(direct: &DirectEventContent, room_id: &RoomId) -> BTreeSet<String> {
    direct
        .iter()
        .filter(|(_, rooms)| rooms.iter().any(|r| r == room_id))
        .map(|(user, _)| user.to_string())
        .collect()
}

/// The other joined members of a room, apart from `except`, fresh from the
/// server: the local member list is only loaded once and may miss recent
/// joins and leaves.
async fn other_members(
    client: &Client,
    room: &Room,
    except: Option<&UserId>,
) -> anyhow::Result<BTreeSet<OwnedUserId>> {
    let me = client.user_id().context("not logged in")?;
    let response = client
        .send(joined_members::Request::new(room.room_id().to_owned()))
        .await
        .with_context(|| format!("cannot list the members of {}", room.room_id()))?;
    Ok(response
        .joined
        .into_keys()
        .filter(|u| u != me && Some(&**u) != except)
        .collect())
}

/// A DM whose partners in `m.direct` were updated: before and after.
#[derive(Debug, Serialize)]
pub(crate) struct DirectChange {
    room_id: OwnedRoomId,
    name: String,
    before: BTreeSet<String>,
    after: BTreeSet<String>,
}

/// Mark `room` as DM with its current other members but `except` (step 6:
/// the old account, which is about to leave). Returns the change, if any.
async fn sync_direct_targets(
    client: &Client,
    room: &Room,
    except: &UserId,
) -> anyhow::Result<Option<DirectChange>> {
    let mut direct = fetch_direct(client).await?;
    let before = direct_targets(&direct, room.room_id());
    let targets = other_members(client, room, Some(except)).await?;
    if !set_direct_targets(&mut direct, room.room_id(), &targets) {
        return Ok(None);
    }
    client.account().set_account_data(direct).await?;
    Ok(Some(DirectChange {
        room_id: room.room_id().to_owned(),
        name: room.display_name().await?.to_string(),
        before,
        after: targets.iter().map(ToString::to_string).collect(),
    }))
}

#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct DirectChanges(pub(crate) Vec<DirectChange>);

impl Output for DirectChanges {
    fn human(&self) -> String {
        let mut table = output::table();
        table.set_header(vec!["NAME", "ROOM ID", "BEFORE", "AFTER"]);
        let join = |users: &BTreeSet<String>| users.iter().cloned().collect::<Vec<_>>().join(" ");
        for change in &self.0 {
            table.add_row(vec![
                change.name.clone(),
                change.room_id.to_string(),
                join(&change.before),
                join(&change.after),
            ]);
        }
        table.to_string()
    }
}

/// `mn room fix-direct`: point every joined DM in `m.direct` at the room's
/// current other members. Run it after DM partners migrated to new
/// accounts: their old account is replaced by the new one.
pub(crate) async fn fix_direct(client: &Client, dry_run: bool) -> anyhow::Result<DirectChanges> {
    let mut direct = fetch_direct(client).await?;
    let room_ids: BTreeSet<OwnedRoomId> = direct.values().flatten().cloned().collect();
    let mut changes = Vec::new();
    for room_id in room_ids {
        let Some(room) = client.get_room(&room_id) else {
            continue;
        };
        if room.state() != RoomState::Joined {
            continue;
        }
        let targets = other_members(client, &room, None).await?;
        // A DM everyone else left stays one; there is nobody to point to.
        if targets.is_empty() {
            continue;
        }
        let before = direct_targets(&direct, &room_id);
        if set_direct_targets(&mut direct, &room_id, &targets) {
            changes.push(DirectChange {
                room_id,
                name: room.display_name().await?.to_string(),
                before,
                after: targets.iter().map(ToString::to_string).collect(),
            });
        }
    }
    if !changes.is_empty() && !dry_run {
        client.account().set_account_data(direct).await?;
    }
    Ok(DirectChanges(changes))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use matrix_sdk::ruma::events::direct::{DirectEventContent, OwnedDirectUserIdentifier};
    use matrix_sdk::ruma::events::room::power_levels::UserPowerLevel;
    use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId, int, owned_room_id};

    use super::{Step, direct_targets, set_direct_targets, target_power_level};

    fn direct(entries: &[(&str, &[&str])]) -> DirectEventContent {
        let mut content = DirectEventContent::default();
        for (user, rooms) in entries {
            content.insert(
                OwnedDirectUserIdentifier::from(*user),
                rooms
                    .iter()
                    .map(|r| OwnedRoomId::try_from(*r).unwrap())
                    .collect(),
            );
        }
        content
    }

    fn users(ids: &[&str]) -> BTreeSet<OwnedUserId> {
        ids.iter()
            .map(|u| OwnedUserId::try_from(*u).unwrap())
            .collect()
    }

    #[test]
    fn direct_targets_replace_the_old_partner() {
        let dm = owned_room_id!("!dm:old.example");
        let mut content = direct(&[
            (
                "@bob:old.example",
                &["!dm:old.example", "!other:old.example"],
            ),
            ("@carol:old.example", &["!dm:old.example"]),
        ]);

        let changed = set_direct_targets(&mut content, &dm, &users(&["@bob:new.example"]));

        assert!(changed);
        assert_eq!(
            direct_targets(&content, &dm),
            BTreeSet::from(["@bob:new.example".to_owned()])
        );
        // Other rooms stay, partners without rooms are dropped.
        assert_eq!(
            direct_targets(&content, &owned_room_id!("!other:old.example")),
            BTreeSet::from(["@bob:old.example".to_owned()])
        );
        assert!(!content.contains_key(&OwnedDirectUserIdentifier::from("@carol:old.example")));
    }

    #[test]
    fn direct_targets_are_unchanged_if_right_already() {
        let dm = owned_room_id!("!dm:old.example");
        let mut content = direct(&[("@bob:old.example", &["!dm:old.example"])]);
        let before = serde_json::to_value(&content).unwrap();

        assert!(!set_direct_targets(
            &mut content,
            &dm,
            &users(&["@bob:old.example"])
        ));
        assert_eq!(serde_json::to_value(&content).unwrap(), before);
    }

    #[test]
    fn both_partners_while_only_one_side_migrated() {
        let dm = owned_room_id!("!dm:old.example");
        let mut content = DirectEventContent::default();
        set_direct_targets(
            &mut content,
            &dm,
            &users(&["@bob:old.example", "@bob:new.example"]),
        );
        assert_eq!(direct_targets(&content, &dm).len(), 2);
    }

    #[test]
    fn new_account_gets_the_old_power_level() {
        assert_eq!(
            target_power_level(UserPowerLevel::Int(int!(50)), int!(100)),
            int!(50)
        );
        // A room version 12 creator: the closest is the highest level.
        assert_eq!(
            target_power_level(UserPowerLevel::Infinite, int!(150)),
            int!(150)
        );
        assert_eq!(
            target_power_level(UserPowerLevel::Infinite, int!(50)),
            int!(100)
        );
    }

    #[test]
    fn steps_are_ordered_and_stored_as_words() {
        assert!(Step::Pending < Step::Invited && Step::Verified < Step::Done);
        assert_eq!(
            serde_json::to_string(&Step::PowerLevel).unwrap(),
            "\"power-level\""
        );
    }
}
