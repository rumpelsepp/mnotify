use std::io::IsTerminal;
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
use clap_verbosity_flag::Verbosity;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::deserialized_responses::EncryptionInfo;
use matrix_sdk::ruma::api::client::filter::FilterDefinition;
use matrix_sdk::ruma::api::client::receipt::create_receipt::v3::ReceiptType;
use matrix_sdk::ruma::events::receipt::ReceiptThread;
use matrix_sdk::ruma::events::{AnySyncTimelineEvent, Mentions};
use matrix_sdk::ruma::presence::PresenceState;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedEventId, OwnedRoomId, OwnedRoomOrAliasId, OwnedUserId};
use matrix_sdk::{Room, RoomState};

mod archive;
mod client;
mod output;
mod terminal;

use crate::client::lock::AccountLock;
use crate::client::profile::{self, Profile};
use crate::client::recovery::NOT_CROSS_SIGNED;
use crate::client::room::{self as rooms, RoomLink};
use crate::client::sync::Scope;
use crate::client::{Addressing, Client, NewRoom, Relation, TextKind, session};
use crate::output::{Events, Record, Rooms};

const CRATE_NAME: &str = clap::crate_name!();

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Cli {
    #[command(flatten)]
    verbose: Verbosity,

    /// Print machine-readable JSON instead of tables and text
    #[arg(long, global = true)]
    json: bool,

    /// Use this profile: its own login, state and lock, for several accounts
    /// or devices side by side
    #[arg(
        short,
        long,
        global = true,
        env = "MN_PROFILE",
        default_value = profile::DEFAULT,
        value_parser = profile::parse_name,
    )]
    profile: String,

    /// Request the full state during sync
    #[arg(long)]
    full_state: bool,

    /// Presence to announce while syncing
    #[arg(long, default_value = "online")]
    presence: PresenceState,

    #[command(subcommand)]
    command: Command,
}

/// The room a command acts on.
#[derive(Args, Debug)]
struct RoomArg {
    /// Room ID (!abc:example.org), alias (#ops:example.org) or a
    /// matrix.to link to it
    #[arg(short, long, env = "MN_ROOM", value_parser = rooms::parse_room)]
    room: OwnedRoomOrAliasId,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Delete the local session, store and secrets of a user (no server call)
    Clean {
        /// Full Matrix ID, e.g. @bot:example.org
        user_id: OwnedUserId,
    },
    /// Manage rooms
    Room {
        #[command(subcommand)]
        action: RoomAction,
    },
    /// Get information about your homeserver and login
    #[command(alias = "hs")]
    Homeserver {
        /// Really print the token
        #[arg(short, long)]
        force: bool,

        /// Include the bearer token
        #[arg(short = 't', long = "token")]
        include_token: bool,
    },
    /// Log in and create the local session store
    Login {
        /// Full Matrix ID, e.g. @bot:example.org
        user_id: OwnedUserId,

        /// Log in via the OAuth 2.0 device grant: `mn` shows a QR code to scan
        #[arg(long, conflicts_with_all = ["sso", "device_code"])]
        qr: bool,

        /// Log in via the OAuth 2.0 device grant: open a URL in any browser
        /// and approve the login there
        #[arg(long, conflicts_with = "sso")]
        device_code: bool,

        /// Log in via the homeserver's SSO flow (e.g. SAML) in a browser
        #[arg(long)]
        sso: bool,

        /// SSO identity provider id (only with --sso; omit to use the server's picker)
        #[arg(long, requires = "sso")]
        idp: Option<String>,

        /// Device name shown to other clients
        #[arg(short, long, default_value = CRATE_NAME)]
        device_name: String,

        /// Homeserver URL; only needed if the server has no .well-known for it
        #[arg(long, value_name = "URL")]
        homeserver: Option<String>,
    },
    /// Log out on the server and delete all local state
    Logout,
    /// Export the joined rooms with their history, files and room keys into
    /// a file encrypted with a passphrase (age; read on stdin if it is no
    /// terminal)
    Export {
        /// The archive to write, or a directory for it; by default
        /// mn-export-<user>-<time>.tar.zst.age in the current directory
        file: Option<PathBuf>,

        /// Only this room (repeatable); all joined rooms if omitted
        #[arg(short, long, value_name = "ROOM", value_parser = rooms::parse_room)]
        room: Vec<OwnedRoomOrAliasId>,

        /// Only the latest N events per room, e.g. to try it out
        #[arg(long, value_name = "N")]
        limit: Option<usize>,

        /// Leave out the room keys
        #[arg(long)]
        no_keys: bool,

        /// Leave out the files (images, ...); imported messages then link to
        /// the originals, as long as their server has them
        #[arg(long)]
        no_media: bool,

        /// Replace an existing file
        #[arg(short, long)]
        force: bool,

        /// Add what is new to the existing archive FILE, instead of exporting
        /// everything again; also retries what was incomplete
        #[arg(short, long, requires = "file", conflicts_with_all = ["force", "limit"])]
        update: bool,
    },
    /// Post the messages of an archive from `mn export` as yourself, each
    /// with its sender and time, into a new room per archived room (or
    /// --into one). Resumable; a second run continues where the first stopped
    Import {
        /// The archive written by `mn export`
        file: PathBuf,

        /// Only the archived room of this name (e.g. the other person of a
        /// direct chat), into your room of the same name or a new one; shows
        /// both and asks first
        #[arg(value_name = "NAME", conflicts_with = "room")]
        name: Option<String>,

        /// Only this room of the archive, by its room ID (repeatable)
        #[arg(short, long, value_name = "ROOM_ID", value_parser = rooms::parse_room_id)]
        room: Vec<OwnedRoomId>,

        /// Post into this room instead of creating one; needs exactly one
        /// archived room
        #[arg(long, value_name = "ROOM", value_parser = rooms::parse_room)]
        into: Option<OwnedRoomOrAliasId>,

        /// Make the new room a direct chat with this user, who is invited;
        /// needs exactly one archived room
        #[arg(long, value_name = "USER_ID", conflicts_with = "into")]
        direct: Option<OwnedUserId>,

        /// Only the latest N messages per room, e.g. to try it out
        #[arg(long, value_name = "N")]
        limit: Option<usize>,

        /// Do not import the room keys
        #[arg(long)]
        no_keys: bool,

        /// Forget an earlier import of the rooms and start over (in a new
        /// room, unless --into)
        #[arg(long)]
        restart: bool,

        /// Only show what would be imported
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Do not ask before importing a room picked by NAME
        #[arg(short, long, requires = "name")]
        yes: bool,

        /// Only check that the archive is intact; needs no login
        #[arg(long, conflicts_with_all = [
            "name", "room", "into", "direct", "limit", "no_keys", "restart", "dry_run",
        ])]
        check: bool,
    },
    /// Dump the latest messages of a room
    Messages {
        #[command(flatten)]
        room: RoomArg,

        /// Number of events to fetch
        #[arg(short, long, default_value = "10")]
        limit: u64,

        /// Only this thread: the event that started it, then the latest replies
        #[arg(long, value_name = "EVENT_ID")]
        thread: Option<OwnedEventId>,
    },
    /// Redact (delete) an event
    Redact {
        #[command(flatten)]
        room: RoomArg,

        /// ID of the event to redact
        #[arg(short, long)]
        event_id: OwnedEventId,

        /// Reason shown to other members
        #[arg(long)]
        reason: Option<String>,
    },
    /// Send a message or file to a room; prints the event ID
    Send {
        #[command(flatten)]
        room: RoomArg,

        /// Render the message as Markdown
        #[arg(short, long, conflicts_with = "attachment")]
        markdown: bool,

        /// Send as notice (m.notice, the convention for bots)
        #[arg(short, long)]
        notice: bool,

        /// Send as emote (/me)
        #[arg(short, long, conflicts_with = "notice")]
        emote: bool,

        /// Send this file instead of a text message
        #[arg(short, long, conflicts_with_all = ["message", "notice", "emote"])]
        attachment: Option<PathBuf>,

        /// Reply to this event; stays in its thread if it is in one
        #[arg(long, value_name = "EVENT_ID")]
        reply_to: Option<OwnedEventId>,

        /// Post into the thread of this event, starting one if there is none
        #[arg(long, value_name = "EVENT_ID", conflicts_with = "reply_to")]
        thread: Option<OwnedEventId>,

        /// Notify this user (repeatable)
        #[arg(long, value_name = "USER_ID")]
        mention: Vec<OwnedUserId>,

        /// Notify everyone in the room (@room); needs the power level for it
        #[arg(long)]
        mention_room: bool,

        /// Message text; read from stdin if omitted
        message: Option<String>,
    },
    /// Sync forever and print incoming timeline events as JSON lines
    Sync {
        /// Only print events of this room (ID, alias or matrix.to link)
        #[arg(short, long, value_parser = rooms::parse_room)]
        room: Option<OwnedRoomOrAliasId>,

        /// Mark all received messages as read
        #[arg(long)]
        receipt: bool,
    },
    /// Send typing notifications
    Typing {
        #[command(flatten)]
        room: RoomArg,

        /// Disable typing
        #[arg(long)]
        disable: bool,
    },
    /// Verify this device with another of your devices: wait for a request started there, or start one with --device
    Verify {
        /// Device ID of one of your own devices to start verifying
        #[arg(long)]
        device: Option<matrix_sdk::ruma::OwnedDeviceId>,
    },
    /// Manage key backup and cross-signing recovery
    Recovery {
        #[command(subcommand)]
        action: RecoveryAction,
    },
    /// Ask the homeserver who we are
    Whoami,
}

#[derive(Debug, Subcommand)]
enum RoomAction {
    /// Join a room or accept an invite
    Join {
        /// Room ID (!abc:example.org), alias (#ops:example.org) or a
        /// matrix.to link to it, whose servers (via) are used to join
        #[arg(value_parser = rooms::parse_room_link)]
        room: RoomLink,
    },
    /// List the rooms you are in, with details
    List,
    /// Details of one room: name, members, encryption, ...
    Info {
        #[command(flatten)]
        room: RoomArg,
    },
    /// Create a room and print its ID; end-to-end encrypted unless --unencrypted
    Create {
        /// Room name shown to members
        #[arg(long)]
        name: Option<String>,

        /// Room topic
        #[arg(long)]
        topic: Option<String>,

        /// Local part of an alias to publish, e.g. `ops` for #ops:example.org
        #[arg(long, value_name = "LOCALPART")]
        alias: Option<String>,

        /// Invite this user (repeatable)
        #[arg(long, value_name = "USER_ID")]
        invite: Vec<OwnedUserId>,

        /// Let anyone join, not just invited users
        #[arg(long)]
        public: bool,

        /// Do not enable end-to-end encryption (cannot be turned off later)
        #[arg(long)]
        unencrypted: bool,
    },
}

#[derive(Debug, Subcommand)]
enum RecoveryAction {
    /// Print recovery, key-backup and cross-signing status
    Status,
    /// Bootstrap cross-signing and key backup, then print the recovery key
    Enable,
    /// Restore secrets from a recovery key (read from stdin if omitted)
    Recover { recovery_key: Option<String> },
    /// Replace the recovery key with a fresh one
    Reset,
    /// Turn off recovery and delete the server-side key backup
    Disable,
}

/// What a command needs synced before it runs.
enum SyncNeed<'a> {
    Nothing,
    Account,
    Room(&'a OwnedRoomOrAliasId),
    AllRooms,
}

impl Command {
    fn sync_need(&self) -> SyncNeed<'_> {
        match self {
            // `sync` runs its own loop; `login` and `clean` have no session
            // yet.
            Command::Clean { .. } | Command::Login { .. } | Command::Sync { .. } => {
                SyncNeed::Nothing
            }
            Command::Messages { room, .. }
            | Command::Redact { room, .. }
            | Command::Send { room, .. }
            | Command::Typing { room, .. } => SyncNeed::Room(&room.room),
            Command::Room {
                action: RoomAction::Info { room },
            } => SyncNeed::Room(&room.room),
            // `import` posts into rooms it created in an earlier run.
            Command::Room {
                action: RoomAction::List,
            }
            | Command::Export { .. }
            | Command::Import { .. } => SyncNeed::AllRooms,
            Command::Room { .. }
            | Command::Homeserver { .. }
            | Command::Logout
            | Command::Verify { .. }
            | Command::Recovery { .. }
            | Command::Whoami => SyncNeed::Account,
        }
    }
}

async fn on_room_message(
    event: Raw<AnySyncTimelineEvent>,
    room: Room,
    encryption_info: Option<EncryptionInfo>,
    receipt: bool,
    json: bool,
) -> anyhow::Result<()> {
    if room.state() != RoomState::Joined {
        return Ok(());
    }

    if receipt && let Some(event_id) = event.get_field::<OwnedEventId>("event_id")? {
        room.send_single_receipt(ReceiptType::Read, ReceiptThread::Unthreaded, event_id)
            .await?;
    }

    if json {
        println!("{}", event.json());
    } else {
        let unproven = output::sender_unproven(encryption_info.as_ref());
        println!("{}", output::event_line(event.json(), unproven));
    }
    Ok(())
}

async fn create_client(profile: &Profile, cmd: &Command) -> anyhow::Result<Client> {
    match cmd {
        Command::Login {
            user_id,
            device_name,
            homeserver,
            ..
        } => {
            if session::Meta::exists(profile)? {
                let current = session::Meta::load(profile)
                    .map(|m| m.user_id.to_string())
                    .unwrap_or_else(|_| "another user".into());
                bail!(
                    "profile \"{profile}\" is already logged in as {current}; run `mn logout` \
                     first, or log in with another profile: `mn -p <name> login ...`"
                );
            }
            Client::new(
                profile.clone(),
                user_id.clone(),
                device_name.clone(),
                homeserver.as_deref(),
            )
            .await
        }
        _ => Client::from_meta(profile).await?.ensure_logged_in(),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Cli::parse();
    // Lazy-load room members: a large account syncs a lot faster this way, and
    // the sync token is persisted in the SQLite store by the SDK, so repeated
    // invocations only fetch the delta.
    let sync_settings = SyncSettings::default()
        .filter(FilterDefinition::with_lazy_loading().into())
        .full_state(args.full_state);

    // Logs go to stderr so they never corrupt the JSON on stdout. `RUST_LOG`
    // wins if set, otherwise the verbosity flags decide the level.
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        let mut directives = args.verbose.tracing_level_filter().to_string();
        // At the default level the SDK logs expected 404s (e.g. "Account
        // data not found") as errors; real failures still reach us as `Err`.
        if !args.verbose.is_present() {
            // Our own warnings are meant for the user, though.
            directives.push_str(",matrix_sdk::http_client=off,mn=warn");
        }
        tracing_subscriber::EnvFilter::new(directives)
    });
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    profile::migrate_legacy_layout().context("migrate the local state into profiles")?;
    let profile = Profile::new(args.profile.clone());

    if let Command::Clean { user_id } = &args.command {
        // Not while another process still uses the store.
        let _lock = AccountLock::acquire(&profile, user_id).await?;
        session::clean(&profile, user_id);
        return Ok(());
    }

    if let Command::Import {
        file, check: true, ..
    } = &args.command
    {
        let passphrase = terminal::read_passphrase(false)?;
        return output::print(args.json, &archive::check(file, &passphrase)?);
    }

    let client = create_client(&profile, &args.command).await?;
    // The default for every sync request, /v3/sync and sliding sync alike.
    client.set_presence(args.presence, None, false).await?;

    let result = run(args.command, &client, sync_settings, args.json).await;

    // Let background E2EE setup finish (also after an error): exiting while it
    // runs makes the SDK log spurious errors or even panic on shutdown.
    client
        .encryption()
        .wait_for_e2ee_initialization_tasks()
        .await;
    if terminal::abandon_prompt() {
        if let Err(e) = &result {
            eprintln!("Error: {e:?}");
        }
        std::process::exit(i32::from(result.is_err()));
    }
    result
}

async fn run(
    command: Command,
    client: &Client,
    sync_settings: SyncSettings,
    json: bool,
) -> anyhow::Result<()> {
    match command.sync_need() {
        SyncNeed::Nothing => {}
        SyncNeed::Account => {
            client
                .catch_up(Scope::Account, sync_settings.clone())
                .await?
        }
        SyncNeed::AllRooms => {
            client
                .catch_up(Scope::AllRooms, sync_settings.clone())
                .await?
        }
        SyncNeed::Room(room) => {
            let room_id = client.resolve_room_id(room).await?;
            client
                .catch_up(Scope::Room(&room_id), sync_settings.clone())
                .await?
        }
    }

    match command {
        Command::Clean { .. } => unreachable!("handled before the client is built"),
        Command::Homeserver {
            force,
            include_token,
        } => {
            let token = if include_token {
                if !force {
                    bail!(
                        "refusing to print the access token without -f/--force; \
                         it grants full access to your account"
                    );
                }
                client.access_token()
            } else {
                None
            };

            let out = Record::new()
                .field("home_server", client.homeserver().as_str())
                .field("user_id", client.user_id().context("not logged in")?)
                .field("token", token);
            output::print(json, &out)?;
        }
        Command::Login {
            user_id,
            device_name,
            qr,
            device_code,
            sso,
            idp,
            ..
        } => {
            if client.logged_in() {
                bail!("{user_id} is already logged in; run `mn logout` first");
            }

            if sso {
                client
                    .login_sso(idp.as_deref())
                    .await
                    .context("SSO login failed")?;
            } else if qr {
                client.login_qr().await.context("QR login failed")?;
            } else if device_code {
                client
                    .login_device_code()
                    .await
                    .context("device code login failed")?;
            } else {
                let password = terminal::read_password()?;
                client
                    .login_password(&password)
                    .await
                    .context("login failed")?;
            }

            anyhow::ensure!(
                client.user_id().is_some_and(|u| u == user_id),
                "logged in as {:?}, not {user_id}",
                client.user_id(),
            );

            if let Some(path) = session::secrets_file(client.profile(), &user_id)? {
                eprintln!(
                    "warning: no system keyring in use; the access token and the store \
                     passphrase are kept in plain text in {} (mode 0600). Anyone who can \
                     read this file can act as {user_id}.",
                    path.display()
                );
            }

            // The SDK creates cross-signing keys in the background if the
            // account has none yet; wait for it before reporting the state.
            client
                .encryption()
                .wait_for_e2ee_initialization_tasks()
                .await;
            if !client.is_cross_signed().await? {
                eprintln!("warning: {NOT_CROSS_SIGNED}.");
            } else if !client.recovery_enabled() {
                eprintln!(
                    "hint: run `mn recovery enable` to keep the cross-signing keys in \
                     secret storage; without it, a future login cannot be cross-signed."
                );
            }

            session::Meta {
                user_id,
                device_name,
                homeserver: client.homeserver().to_string(),
                sliding_sync: client.detect_sliding_sync().await,
            }
            .dump(client.profile())?;
        }
        Command::Room {
            action:
                RoomAction::Create {
                    name,
                    topic,
                    alias,
                    invite,
                    public,
                    unencrypted,
                },
        } => {
            let room = client
                .create_room(NewRoom {
                    name,
                    topic,
                    alias,
                    invite,
                    direct: false,
                    public,
                    encrypted: !unencrypted,
                })
                .await?;
            let out = Record::new()
                .field("room_id", room.room_id())
                .headline("room_id");
            output::print(json, &out)?;
        }
        Command::Room {
            action: RoomAction::Join { room },
        } => {
            let joined = client.join(&room).await?;
            let out = Record::new()
                .field("room_id", joined.room_id())
                .headline("room_id");
            output::print(json, &out)?;
        }
        Command::Logout => {
            client.logout().await?;
        }
        Command::Export {
            file,
            room,
            limit,
            no_keys,
            no_media,
            force,
            update,
        } => {
            let user_id = client.user_id().context("not logged in")?;
            let mut file = match file {
                Some(file) if !file.is_dir() => file,
                dir => {
                    let dir = dir.unwrap_or_default();
                    archive::partial::unfinished(&dir, user_id).unwrap_or_else(|| {
                        dir.join(archive::file_name(user_id, &jiff::ZonedDateTime::now()))
                    })
                }
            };
            // Before the export, which can take long.
            if update {
                anyhow::ensure!(
                    file.is_file(),
                    "{} does not exist; export without --update first",
                    file.display()
                );
                // Replace the archive, not a link to it.
                file = file.canonicalize()?;
            } else if !force && file.exists() {
                bail!(
                    "{} exists; pass --update to add what is new, or --force to replace it",
                    file.display()
                );
            }
            let goes_on = archive::partial::is_started(&file);
            if goes_on {
                eprintln!(
                    "Going on with the interrupted export in {}",
                    archive::partial::dir_of(&file).display()
                );
            }
            let passphrase = terminal::read_passphrase(!update && !goes_on)?;
            let mut rooms = Vec::new();
            for r in &room {
                rooms.push(client.resolve_room_id(r).await?);
            }
            let opts = archive::export::Options {
                rooms,
                limit,
                keys: !no_keys,
                media: !no_media,
            };
            let target = archive::export::Target {
                file: &file,
                passphrase: &passphrase,
                update,
                force,
            };
            let report = archive::export::export(client, &opts, &target).await?;
            output::print(json, &report)?;
            let failed = report.failed();
            if failed > 0 {
                bail!(
                    "{} was written, but {failed} rooms are incomplete; \
                     complete them later with --update",
                    file.display()
                );
            }
        }
        Command::Import {
            file,
            name,
            room,
            into,
            direct,
            limit,
            no_keys,
            restart,
            dry_run,
            yes,
            check: _,
        } => {
            let ask = name.is_some() && !yes && !dry_run;
            if ask && !std::io::stdin().is_terminal() {
                bail!("cannot ask whether to import without a terminal; pass --yes");
            }
            if direct.is_some() && direct.as_deref() == client.user_id() {
                bail!("--direct takes the other person, not yourself");
            }
            let passphrase = terminal::read_passphrase(false)?;
            let archive = archive::Archive::read(&file, &passphrase)?;
            let mut into = match into {
                Some(room) => Some(client.joined_room(&room).await?),
                None => None,
            };
            let mut room = room;
            let picked = name.is_some();
            if let Some(name) = name {
                let pick = archive::import::pick(
                    client,
                    &archive,
                    &name,
                    into,
                    direct.as_deref(),
                    restart,
                )
                .await?;
                eprint!("{}", pick.summary);
                if ask && !tokio::task::spawn_blocking(|| terminal::confirm("import?")).await?? {
                    bail!("not imported");
                }
                room = vec![pick.room_id];
                into = pick.target;
            }
            let opts = archive::import::Options {
                rooms: room,
                into,
                direct,
                limit,
                keys: !no_keys,
                restart,
                dry_run,
            };
            if !picked {
                archive::import::warn_before(client, &archive, &opts).await?;
            }
            let report = archive::import::import(client, archive, &opts).await?;
            output::print(json, &report)?;
            let failed = report.failed();
            if failed > 0 {
                bail!("{failed} rooms failed; run mn import again to continue");
            }
        }
        Command::Messages {
            room,
            limit,
            thread,
        } => {
            let room = client.joined_room(&room.room).await?;
            let events = match thread {
                Some(root) => client.thread(&room, &root, limit).await?,
                None => client.messages(&room, limit).await?,
            };
            let events = events.into_iter().map(|e| output::Event {
                unproven: output::sender_unproven(e.encryption_info().map(|i| &**i)),
                raw: e.into_raw().into_json(),
            });
            output::print(json, &Events(events.collect()))?;
        }
        Command::Room {
            action: RoomAction::Info { room },
        } => {
            let room = room.room;
            let room_id = client.resolve_room_id(&room).await?;
            let Some(room) = client.get_room(&room_id) else {
                bail!("unknown room: {room}");
            };
            output::print(json, &client.query_room(room).await?)?;
        }
        Command::Room {
            action: RoomAction::List,
        } => {
            let mut rooms = Vec::new();
            for room in client.rooms() {
                rooms.push(client.query_room(room).await?);
            }
            rooms.sort_by(|a, b| a.display_name.cmp(&b.display_name));
            output::print(json, &Rooms(rooms))?;
        }
        Command::Redact {
            room,
            event_id,
            reason,
        } => {
            let room = client.joined_room(&room.room).await?;
            room.redact(&event_id, reason.as_deref(), None).await?;
        }
        // Both ways end once the other device has shared the secrets after
        // the verification; the sync keeps running until then so they arrive.
        Command::Verify { device } => match device {
            Some(device_id) => {
                let verify = async {
                    client.verify_device(&device_id).await?;
                    client.wait_for_secrets().await
                };
                tokio::select! {
                    r = verify => r?,
                    r = client.sync_forever(Scope::Account, sync_settings.clone()) => r?,
                }
            }
            None => {
                let mut outcomes = client.set_sas_handlers().await?;
                let device_id = client.device_id().map(|d| d.as_str()).unwrap_or("?");
                eprintln!(
                    "Waiting for a verification request. Start it on the other device \
                     by selecting this session ({device_id}) in its session list."
                );
                let verify = async {
                    outcomes
                        .recv()
                        .await
                        .context("the verification handler stopped")??;
                    client.wait_for_secrets().await
                };
                tokio::select! {
                    r = verify => r?,
                    r = client.sync_forever(Scope::Account, sync_settings.clone()) => r?,
                }
            }
        },
        Command::Recovery { action } => match action {
            RecoveryAction::Status => {
                output::print(json, &client.recovery_status().await?)?;
            }
            RecoveryAction::Enable => {
                let key = client.recovery_enable().await?;
                let out = Record::new()
                    .field("recovery_key", key)
                    .headline("recovery_key");
                output::print(json, &out)?;
            }
            RecoveryAction::Recover { recovery_key } => {
                let key = match recovery_key {
                    Some(k) => k,
                    None => terminal::read_stdin_to_string()?,
                };
                client.recovery_recover(&key).await?;
            }
            RecoveryAction::Reset => {
                let key = client.recovery_reset().await?;
                let out = Record::new()
                    .field("recovery_key", key)
                    .headline("recovery_key");
                output::print(json, &out)?;
            }
            RecoveryAction::Disable => {
                client.recovery_disable().await?;
            }
        },
        Command::Send {
            room,
            reply_to,
            thread,
            mention,
            mention_room,
            markdown,
            notice,
            emote,
            attachment,
            message,
        } => {
            let room = client.joined_room(&room.room).await?;
            anyhow::ensure!(
                !room.latest_encryption_state().await?.is_encrypted()
                    || client.is_cross_signed().await?,
                "{NOT_CROSS_SIGNED}"
            );

            if mention_room {
                client.ensure_can_mention_room(&room).await?;
            }
            let mut mentions = Mentions::with_user_ids(mention);
            mentions.room = mention_room;
            let addressing = Addressing {
                relation: reply_to
                    .map(Relation::Reply)
                    .or(thread.map(Relation::Thread)),
                mentions,
            };
            let event_id = if let Some(path) = attachment {
                client.send_attachment(&room, path, addressing).await?
            } else {
                let body = match message {
                    Some(message) => message,
                    None => terminal::read_message()?,
                };
                anyhow::ensure!(!body.trim().is_empty(), "refusing to send an empty message");

                let kind = if notice {
                    TextKind::Notice
                } else if emote {
                    TextKind::Emote
                } else {
                    TextKind::Text
                };
                client
                    .send_text(&room, &body, kind, markdown, addressing)
                    .await?
            };

            let out = Record::new()
                .field("room_id", room.room_id())
                .field("event_id", event_id)
                .headline("event_id");
            output::print(json, &out)?;
        }
        Command::Sync { room, receipt } => {
            let room_id = match &room {
                Some(room) => Some(client.resolve_room_id(room).await?),
                None => None,
            };
            match &room_id {
                Some(room_id) => {
                    client.add_room_event_handler(room_id, move |event, room, info| async move {
                        on_room_message(event, room, info, receipt, json).await
                    });
                }
                None => {
                    client.add_event_handler(move |event, room, info| async move {
                        on_room_message(event, room, info, receipt, json).await
                    });
                }
            }

            let scope = match &room_id {
                Some(room_id) => Scope::Room(room_id),
                None => Scope::AllRooms,
            };
            client.sync_forever(scope, sync_settings.clone()).await?;
        }
        Command::Typing { room, disable } => {
            let room = client.joined_room(&room.room).await?;
            client.set_typing(&room, !disable).await?;
        }
        Command::Whoami => {
            let resp = client.whoami().await?;
            let out = Record::new()
                .field("user_id", resp.user_id)
                .field("device_id", resp.device_id)
                .field("is_guest", resp.is_guest);
            output::print(json, &out)?;
        }
    };

    Ok(())
}
