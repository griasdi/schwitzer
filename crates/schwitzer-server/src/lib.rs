//! schwitzer server: hosts the rooms, their tasks and who works on what, over
//! weida (QUIC).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use rusqlite::Connection;
use schwitzer_proto::{
    ApiError, Event, MAX_EVENT_FRAME, MAX_RPC_BYTES, Member, MemberId, PATH_EVENTS, PATH_RPC,
    RoomId, RoomState, ServerAddr, Task, encoded_len,
};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use weida::{
    Binding, ClientTrust, FilesOptions, IdentitySource, Listener, Runtime, RuntimeConfig, ServerTls,
};

mod auth;
mod debug;
mod events;
mod hub;
mod limit;
mod outbox;
mod release;
mod rpc;
mod store;
mod update;

use hub::{Hub, Sessions};
use outbox::{Audience, Outbox};
use store::{R, Store};

pub use update::AutoUpdate;

/// The program name the server sends to GitHub as its user agent.
const PROGRAM: &str = "schwitzer-server";

/// How the server is run.
#[derive(Debug, Clone)]
pub struct Options {
    /// UDP address to listen on; port 0 picks a free one.
    pub listen: SocketAddr,
    /// Host name or address clients use to reach the server; it is also the
    /// name in the server's certificate.
    pub public_host: String,
    /// Directory for the database and the server's identity.
    pub data_dir: PathBuf,
    /// The release check; `None` checks nothing (and cannot auto update).
    pub releases: Option<Releases>,
}

/// The release check of a server.
#[derive(Debug, Clone)]
pub struct Releases {
    /// GitHub API URL of the release list, checked every two minutes.
    pub url: String,
    /// Installs the newest build of its channel (see [`AutoUpdate`]) over the program file and
    /// stops with [`Stop::Updated`].
    pub auto_update: Option<AutoUpdate>,
}

/// What every request handler shares.
pub(crate) struct Shared {
    pub store: Store,
    pub hub: Hub,
    pub sessions: Sessions,
    /// The app release announced to every stream, once the release check found one.
    pub release: Mutex<Option<semver::Version>>,
    /// Request budget per member.
    pub limits: limit::Limits,
    /// The running debug sessions.
    pub debug: debug::DebugRuns,
    /// Debug log bytes per member.
    pub log_budget: limit::ByteBudget,
}

/// What a room snapshot (`Event::Room`) may take. Name changes are not checked; the 64 KiB
/// left of the frame cover them (at most 64 bytes per member and room).
const ROOM_BYTES: usize = MAX_EVENT_FRAME - 64 * 1024;
/// What a task may take: a reply wraps it in at most three enum tags and must fit
/// `MAX_RPC_BYTES`.
const TASK_BYTES: usize = MAX_RPC_BYTES - 16;

/// Refuses a room snapshot above [`ROOM_BYTES`].
pub(crate) fn require_room_fits(snapshot: &Event) -> Result<(), ApiError> {
    if encoded_len(snapshot) > ROOM_BYTES {
        return Err(ApiError::Invalid(
            "the room is full: its tasks, notes, members and sessions must stay under 4 MiB".into(),
        ));
    }
    Ok(())
}

/// Refuses a task above [`TASK_BYTES`].
pub(crate) fn require_task_fits(task: &Task) -> Result<(), ApiError> {
    if encoded_len(task) > TASK_BYTES {
        return Err(ApiError::Invalid(
            "the task is full: with its notes it must stay under 1 MiB".into(),
        ));
    }
    Ok(())
}

pub(crate) type State = Arc<Shared>;

impl Shared {
    /// A server's shared state on `store`: nobody online, no release, full budgets.
    pub(crate) fn new(store: Store) -> Self {
        Shared {
            store,
            hub: Hub::default(),
            sessions: Sessions::default(),
            release: Mutex::new(None),
            limits: limit::Limits::default(),
            debug: debug::DebugRuns::default(),
            log_budget: limit::ByteBudget::default(),
        }
    }

    /// The full state of a room: its stored members and tasks, with presence
    /// from the hub and the sessions held in memory.
    pub fn room_state(&self, conn: &Connection, room: &RoomId) -> R<RoomState> {
        let mut state = store::room_state(conn, room)?;
        for member in &mut state.members {
            member.online = self.hub.is_online(&member.id);
        }
        state.sessions = self.sessions.of_room(room);
        state.debug = self.debug.of_room(room);
        Ok(state)
    }

    /// Refuses when `room`'s snapshot, as it would be sent now (uncommitted changes of `conn`'s
    /// transaction included), exceeds [`ROOM_BYTES`].
    pub fn require_room_fits(&self, conn: &Connection, room: &RoomId) -> R<()> {
        Ok(require_room_fits(&Event::Room(
            self.room_state(conn, room)?,
        ))?)
    }

    /// Queues, for every room of `member`, their name and presence.
    pub fn announce(&self, conn: &Connection, member: &MemberId, out: &mut Outbox) -> R<()> {
        let info = Member {
            id: *member,
            name: store::person_name(conn, member)?,
            online: self.hub.is_online(member),
        };
        for room in store::rooms_of(conn, member)? {
            out.push(
                Audience::Room(room),
                Event::Member {
                    room,
                    member: info.clone(),
                },
            );
        }
        Ok(())
    }
}

/// Why a running server stops.
#[derive(Debug)]
pub enum Stop {
    /// An endpoint task ended or panicked: they serve until aborted, so this is a failure.
    Failed(&'static str),
    /// `--auto-update` installed this release over the program file: restart into it with
    /// [`AutoUpdate::restart`].
    Updated {
        version: semver::Version,
        update: AutoUpdate,
    },
}

/// A running server. Dropping it stops the endpoints.
pub struct Server {
    /// How clients reach this server.
    pub addr: ServerAddr,
    tasks: JoinSet<&'static str>,
    /// The release `--auto-update` installs, with what restarts into it; `None` without
    /// auto update.
    installed: Option<(AutoUpdate, oneshot::Receiver<semver::Version>)>,
    binding: Binding,
    _listener: Listener,
    _runtime: Runtime,
}

impl Server {
    /// Waits until the server has to stop and says why. Call it once.
    pub async fn stopped(&mut self) -> Stop {
        let installed = async {
            match self.installed.as_mut() {
                Some((update, rx)) => match rx.await {
                    Ok(version) => (version, update.clone()),
                    Err(_) => std::future::pending().await,
                },
                None => std::future::pending().await,
            }
        };
        let ended = async {
            match self.tasks.join_next().await {
                Some(Ok(name)) => name,
                Some(Err(e)) => {
                    tracing::error!("endpoint task failed: {e}");
                    "panicked task"
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            (version, update) = installed => Stop::Updated { version, update },
            task = ended => Stop::Failed(task),
        }
    }

    /// Stops the endpoint tasks, closes the connections and waits for the
    /// socket to go idle, so the port can be bound again.
    pub async fn shutdown(mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        self.binding.close().await;
    }
}

/// Opens the store and the identity, binds the QUIC endpoint and starts serving.
pub async fn start(opts: Options) -> anyhow::Result<Server> {
    std::fs::create_dir_all(&opts.data_dir)
        .with_context(|| format!("creating {}", opts.data_dir.display()))?;
    let store = Store::open(&opts.data_dir.join("schwitzer.db"))?;
    let source = IdentitySource::files(
        opts.data_dir.join("identity"),
        FilesOptions {
            names: vec![opts.public_host.clone()],
            ..FilesOptions::default()
        },
    )
    .context("loading the server identity")?;
    let fingerprint = source
        .fingerprint()
        .context("server identity fingerprint")?;

    let runtime = Runtime::new(RuntimeConfig::default()).context("starting the weida runtime")?;
    let listener = runtime.listener();
    let binding = listener
        .bind_quic(
            opts.listen,
            ServerTls::new(source).require_client(ClientTrust::AnyKey),
        )
        .await
        .with_context(|| format!("binding {}", opts.listen))?;
    let rpc_replier = listener.replier(PATH_RPC)?;
    let events_replier = listener.replier(PATH_EVENTS)?;

    let state: State = Arc::new(Shared::new(store));
    let mut tasks: JoinSet<&'static str> = JoinSet::new();
    macro_rules! spawn {
        ($name:literal, $task:expr) => {{
            let task = $task;
            tasks.spawn(async move {
                task.await;
                $name
            });
        }};
    }
    spawn!("rpc", rpc::serve(state.clone(), rpc_replier));
    spawn!("events", events::serve(state.clone(), events_replier));
    let mut installed = None;
    if let Some(Releases { url, auto_update }) = opts.releases {
        let update = auto_update.map(|updater| {
            let (tx, rx) = oneshot::channel();
            installed = Some((updater.clone(), rx));
            (updater, tx)
        });
        spawn!("release check", release::watch(state.clone(), url, update));
    }

    let addr = ServerAddr {
        host: opts.public_host,
        port: binding.local_addr().port(),
        fingerprint: *fingerprint.as_bytes(),
    };
    tracing::info!("schwitzer server listening on {}", binding.local_addr());
    Ok(Server {
        addr,
        tasks,
        installed,
        binding,
        _listener: listener,
        _runtime: runtime,
    })
}
