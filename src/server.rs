use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::config::Config;
use crate::ipc::{self, ChannelKind, ClientMessage, SharedWriter};
use crate::platform::{self, SessionListener, Transport};
use crate::runtime::{RuntimePaths, registry_process_matches};
use crate::session::{self, ActorEvent, ActorHandle};

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_CLIENTS: AtomicUsize = AtomicUsize::new(0);
/// Most client connections one session server serves at once.
const MAX_CLIENTS: usize = 32;
/// How often the non-blocking listener is polled for new clients; also bounds how quickly a
/// shutdown request is noticed.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How often shutdown checks whether the actor has finished tearing down panes.
const ACTOR_EXIT_POLL: Duration = Duration::from_millis(10);

struct ClientSlot;

impl ClientSlot {
    fn acquire() -> Option<Self> {
        ACTIVE_CLIENTS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_CLIENTS).then_some(active + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for ClientSlot {
    fn drop(&mut self) {
        ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn run(
    name: String,
    config_path: Option<PathBuf>,
    layout: Option<crate::layout_file::StartupLayout>,
    ready_handle: Option<usize>,
) -> io::Result<()> {
    log::info!(
        event = "server.start",
        session = name.as_str(),
        config:? = config_path.as_deref().map(crate::logging::redact_path),
        layout:? = layout.as_ref().map(|layout| crate::logging::redact_path(layout.path()));
        "server starting"
    );
    platform::prepare_server_process();
    let mut readiness = platform::ReadinessWriter::from_metadata(ready_handle)?;
    match run_inner(name.clone(), config_path, layout, &mut readiness) {
        Ok(()) => {
            log::info!(
                event = "server.exit.success",
                session = name.as_str();
                "server exited cleanly"
            );
            Ok(())
        }
        Err(error) => {
            log::error!(
                event = "server.exit.failure",
                session = name.as_str(),
                error:% = error;
                "server failed"
            );
            readiness.failure(&error);
            Err(error)
        }
    }
}

fn run_inner(
    name: String,
    config_path: Option<PathBuf>,
    layout: Option<crate::layout_file::StartupLayout>,
    readiness: &mut platform::ReadinessWriter,
) -> io::Result<()> {
    let paths =
        RuntimePaths::for_session(&name).map_err(|error| context("runtime paths", error))?;
    clean_stale(&paths).map_err(|error| context("stale-session check", error))?;
    let listener = SessionListener::bind(&paths.socket)
        .map_err(|error| context("bind session endpoint", error))?;

    let mut nonce = [0_u8; 32];
    getrandom::fill(&mut nonce)
        .map_err(|error| io::Error::other(format!("could not create session nonce: {error}")))?;
    let registry = paths
        .write_registry(&name, &nonce)
        .map_err(|error| context("write session registry", error))?;
    let (config, resolved_config_path) =
        Config::load_with_path(config_path.as_deref()).map_err(|error| {
            paths.remove_instance(&registry);
            context("load session config", error)
        })?;
    let (explicit, fallback) = match layout {
        Some(crate::layout_file::StartupLayout::Explicit(path)) => {
            let plan = crate::layout_file::LayoutFile::load(&path).map_err(|error| {
                paths.remove_instance(&registry);
                context("load startup layout", error)
            })?;
            (Some(plan), None)
        }
        Some(crate::layout_file::StartupLayout::Fallback(path)) => (None, Some(path)),
        None => (None, None),
    };
    // Resolved even when persistence is off, because opting out has to discard what a previous run
    // wrote: a snapshot records working directories, and later native agent session identity, so
    // leaving one behind would keep that data for a session that asked not to have any. Failing to
    // resolve is not fatal — a session that cannot persist is still a session that works.
    let snapshot_paths = crate::runtime::SnapshotPaths::for_session(&name).ok();
    let snapshot_paths = match (config.session.auto_snapshot, snapshot_paths) {
        (true, paths) => paths,
        (false, Some(paths)) => {
            for path in [&paths.snapshot, &paths.history] {
                if let Err(error) = crate::session_state::clear(path) {
                    log::warn!(
                        event = "session.snapshot.discard.failure",
                        path:% = crate::logging::redact_path(path),
                        error:% = error;
                        "could not discard a session snapshot"
                    );
                }
            }
            None
        }
        (false, None) => None,
    };
    // Pane history is discarded the moment it is not wanted, without waiting for a write to be
    // triggered by something else. Output alone never marks the shape dirty, so a session that only
    // scrolls would otherwise keep a file full of its own output long after the setting was turned
    // off — and that file is the one holding whatever scrolled past.
    if !config.session.pane_history
        && let Some(paths) = snapshot_paths.as_ref()
        && let Err(error) = crate::session_state::clear(&paths.history)
    {
        log::warn!(
            event = "session.history.discard.failure",
            error:% = error;
            "could not discard pane history"
        );
    }
    // Precedence: an explicit `--layout` is a request and wins; otherwise a snapshot restores the
    // session that existed; otherwise the conventional startup layout builds a new one. A snapshot
    // that cannot be used is reported and skipped, never fatal — losing a restore is a
    // disappointment, but failing to start is a broken multiplexer.
    let (layout, restore, history) = match (explicit, snapshot_paths.as_ref()) {
        (Some(layout), _) => (Some(layout), None, None),
        (None, Some(paths)) => match restore_snapshot(&paths.snapshot) {
            Some((layout, extras)) => {
                // Only read when the shape it belongs to was usable: history is keyed by the slots
                // that shape assigns, so replaying it against a different layout would put one
                // pane's output in another's scrollback.
                let history = config
                    .session
                    .pane_history
                    .then(|| restore_history(&paths.history))
                    .flatten();
                (Some(layout), Some(extras), history)
            }
            None => (None, None, None),
        },
        (None, None) => (None, None, None),
    };
    // Resolve defaults only after recovery. A template can run commands and must never
    // replace a restored session, even if it appeared since the last shutdown.
    let layout = layout.or_else(|| {
        let path = fallback?;
        crate::layout_file::LayoutFile::load(&path)
            .map_err(|error| {
                log::warn!(event = "session.layout.fallback.failure", error:% = error;
                "ignoring an unavailable default layout");
            })
            .ok()
    });
    let actor = session::start(session::SessionOptions {
        name: name.clone(),
        config,
        config_path: resolved_config_path,
        vivid_endpoint: paths.vivid_socket.clone(),
        layout,
        restore,
        history,
        snapshot_paths,
    })
    .map_err(|error| {
        paths.remove_instance(&registry);
        context("start session actor", error)
    })?;
    install_signal_forwarder(actor.clone())
        .map_err(|error| context("install signal handler", error))?;
    // Between the first panes and the first client, so no pane can be starting meanwhile. macOS
    // cannot open a pipe close-on-exec in one step: a watcher forked at the wrong moment keeps the
    // pipe on which a starting pane reports success, and the server would wait on it for good.
    start_mesh_watcher(&name);
    readiness.success()?;
    log::info!(event = "server.ready"; "server ready, accepting clients");

    while !actor.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok(stream) => {
                log::debug!(event = "server.accept.success"; "accepted client connection");
                let actor = actor.clone();
                thread::Builder::new()
                    .name("vvmux-client-ipc".into())
                    .spawn(move || handle_client(stream, actor))?;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                log::error!(
                    event = "server.accept.failure",
                    error:% = error;
                    "accept failed, shutting down server"
                );
                paths.remove_instance(&registry);
                return Err(error);
            }
        }
    }
    // `shutdown` requests the actor to stop; it does not mean pane process groups have already
    // been reaped. Waiting for the actor's completion prevents the server process from exiting
    // underneath `terminate_children`, which otherwise orphans panes and eventually exhausts the
    // finite PTY pool on macOS.
    while !actor.terminated.load(Ordering::Acquire) {
        thread::sleep(ACTOR_EXIT_POLL);
    }
    paths.remove_instance(&registry);
    Ok(())
}

/// Start the agent mesh watcher, if one is installed.
///
/// Provider control and `SQLite` stay in a child process, never on the session actor. The process
/// has been created by the time this returns; only waiting for it to exit happens on a thread.
fn start_mesh_watcher(name: &str) {
    if std::env::var("AGENT_MESH_WATCH").as_deref() == Ok("off") {
        return;
    }
    let program = std::env::var_os("AGENT_MESH_BIN").unwrap_or_else(|| "vvagent".into());
    // A pane keeps its id when it is moved to another frame, but its `f` changes, and the
    // environment a pane inherited at spawn cannot be edited afterwards. The watcher re-derives
    // addresses from `layout`, which is already the authoritative view.
    let reconcile = std::env::current_exe().ok().map(|exe| {
        let executable = exe.to_string_lossy().into_owned();
        #[cfg(windows)]
        let executable = format!("\"{executable}\"");
        #[cfg(unix)]
        let executable = format!("'{}'", executable.replace('\'', "'\\''"));
        format!("{executable} msg --target {name} layout")
    });
    let mut command = std::process::Command::new(program);
    command
        .args([
            "watch",
            "--runtime",
            "vvmux",
            "--instance",
            name,
            "--parent-pid",
            &std::process::id().to_string(),
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(reconcile) = &reconcile {
        command.args(["--reconcile", reconcile]);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000)
    };
    if let Ok(mut child) = command.spawn() {
        let _ = thread::Builder::new()
            .name("agent-mesh".into())
            .spawn(move || child.wait());
    }
}

/// Load a session snapshot and lower its shape, or report why it will not be used.
///
/// Every failure is the same outcome — start fresh — but they are not the same event, so each is
/// named on the way past. A missing file is the ordinary first run and says nothing.
fn restore_snapshot(
    path: &std::path::Path,
) -> Option<(
    crate::layout_file::LayoutPlan,
    crate::session_state::SnapshotExtras,
)> {
    let snapshot = match crate::session_state::load_snapshot(path) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return None,
        Err(error) => {
            log::warn!(
                event = "session.snapshot.load.failure",
                path:% = crate::logging::redact_path(path),
                error:% = error;
                "ignoring an unreadable session snapshot"
            );
            return None;
        }
    };
    match snapshot.layout.into_plan() {
        Ok(plan) => Some((plan, snapshot.extras)),
        Err(error) => {
            log::warn!(
                event = "session.snapshot.layout.failure",
                path:% = crate::logging::redact_path(path),
                error:% = error;
                "session snapshot does not describe a usable layout"
            );
            None
        }
    }
}

/// Load persisted pane history, or report why it will not be used.
fn restore_history(path: &std::path::Path) -> Option<crate::session_state::SessionHistory> {
    match crate::session_state::load_history(path) {
        Ok(history) => history,
        Err(error) => {
            log::warn!(
                event = "session.history.load.failure",
                path:% = crate::logging::redact_path(path),
                error:% = error;
                "ignoring unreadable pane history"
            );
            None
        }
    }
}

fn context(operation: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{operation}: {error}"))
}

pub fn connect(name: &str) -> io::Result<(ipc::RecordReader, SharedWriter)> {
    connect_with_timeout(name, None)
}

fn connect_with_timeout(
    name: &str,
    timeout: Option<Duration>,
) -> io::Result<(ipc::RecordReader, SharedWriter)> {
    let paths = RuntimePaths::for_session(name)?;
    let stream = platform::connect_session(&paths.socket)?;
    if let Some(timeout) = timeout {
        stream.set_read_deadline(timeout)?;
    }
    let _preface = crate::logging::Timing::start("preface", "connect");
    ipc::establish(stream, ChannelKind::Control)
        .map_err(|error| describe_peer_version(&paths, error))
}

/// Name the server behind a VVMX version mismatch so the required restart is unambiguous.
///
/// A session server outlives the binary that spawned it, so rebuilding across a version bump
/// leaves the previous daemon holding the socket. Reporting its PID and version turns "restart the
/// session server" into an instruction the reader can act on without hunting for the process.
fn describe_peer_version(paths: &RuntimePaths, error: io::Error) -> io::Error {
    if error.kind() != io::ErrorKind::InvalidData || error.to_string() != ipc::VERSION_MISMATCH {
        return error;
    }
    version_mismatch(paths.foreign_registry_identity())
}

/// The error for a session server that speaks another VVMX version.
///
/// `identity` is the PID and version the server recorded, when its registry could be read.
pub fn version_mismatch(identity: Option<(u32, Option<u16>)>) -> io::Error {
    let detail = match identity {
        Some((pid, Some(version))) => {
            format!("; session server PID {pid} speaks VVMX v{version}")
        }
        Some((pid, None)) => format!("; session server PID {pid} predates VVMX version recording"),
        None => String::new(),
    };
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{}{detail}, this build speaks VVMX v{}",
            ipc::VERSION_MISMATCH,
            ipc::VERSION
        ),
    )
}

pub fn probe(name: &str) -> io::Result<()> {
    // A stopped server may accept a connection but never send a preface or a pong.
    const PROBE_TIMEOUT: Duration = Duration::from_millis(500);
    let (mut reader, writer) = connect_with_timeout(name, Some(PROBE_TIMEOUT))?;
    writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send(&ClientMessage::Ping)?;
    match reader.recv()? {
        crate::ipc::ServerMessage::Pong => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected session probe reply",
        )),
    }
}

fn handle_client(stream: Transport, actor: ActorHandle) {
    let Some(_slot) = ClientSlot::acquire() else {
        return;
    };
    let Ok((mut reader, writer)) = ipc::establish(stream, ChannelKind::Control) else {
        return;
    };
    let cancel = reader.cancel_handle();
    if writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .enable_queued_output()
        .is_err()
    {
        return;
    }
    let id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    while let Ok(message) = reader.recv_client() {
        let queued = if let ClientMessage::Automation(request) = &message {
            Some(crate::logging::Timing::start(
                "actor_queue",
                request.method.name(),
            ))
        } else {
            None
        };
        if actor
            .sender
            .send(ActorEvent::Client {
                queued,
                id,
                writer: std::sync::Arc::clone(&writer),
                cancel: cancel.clone(),
                message,
            })
            .is_err()
        {
            break;
        }
    }
    cancel.cancel();
    let _ = actor.sender.send(ActorEvent::Disconnected(id));
}

fn clean_stale(paths: &RuntimePaths) -> io::Result<()> {
    if !paths.artifacts_exist() {
        #[cfg(unix)]
        platform::reclaim_orphan_presenter(&paths.vivid_socket)?;
        return Ok(());
    }
    if platform::session_is_connectable(&paths.socket) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "session already exists",
        ));
    }
    discard_unusable_registry(paths)?;
    match paths.read_registry() {
        Ok(registry) => {
            if registry_process_matches(&registry) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    "session owner is alive but its endpoint is unavailable",
                ));
            }
            paths.remove_instance(&registry);
            if paths.artifacts_exist() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "could not remove the exact stale session instance",
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(context("validate stale session registry", error)),
    }
    #[cfg(unix)]
    paths.remove_stale_endpoints();
    Ok(())
}

/// Reclaim a dead session whose registry this build cannot validate.
///
/// A registry written by a different VVMX version, a newer schema, or a truncated write cannot be
/// matched against an exact instance, and the caller has already proven that the recorded endpoint
/// accepts nothing. Refusing to start here would strand the session name until someone deleted the
/// runtime files by hand — and because the client only sees the stale endpoint's own connect error,
/// the reason would never reach the user. Reclaim the name instead, unless the process that wrote
/// the registry is still running.
fn discard_unusable_registry(paths: &RuntimePaths) -> io::Result<()> {
    let error = match paths.read_registry() {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => error,
    };
    if let Some(registry) = paths.read_unvalidated_registry()
        && registry_process_matches(&registry)
    {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!(
                "session server PID {} {} is running but its endpoint is unavailable; stop it before starting this build",
                registry.pid,
                describe_recorded_version(registry.vvmx_version)
            ),
        ));
    }
    paths.remove_unusable_registry();
    match paths.read_registry() {
        Ok(_) => Ok(()),
        Err(retry) if retry.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(context("validate stale session registry", error)),
    }
}

fn describe_recorded_version(version: Option<u16>) -> String {
    match version {
        Some(version) => format!("(VVMX v{version})"),
        None => "(no recorded VVMX version)".to_owned(),
    }
}

#[cfg(unix)]
fn install_signal_forwarder(actor: ActorHandle) -> io::Result<()> {
    let mut signals = signal_hook::iterator::Signals::new([
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGUSR1,
    ])?;
    thread::Builder::new()
        .name("vvmux-signals".into())
        .spawn(move || {
            // Match on the signal: SIGUSR1 asks for a config reload, so it must not fall into the
            // shutdown path the way an unexamined "any signal" check would put it.
            for signal in signals.forever() {
                if signal == libc::SIGUSR1 {
                    let _ = actor.sender.try_send(session::ActorEvent::ConfigChanged);
                    continue;
                }
                actor.shutdown.store(true, Ordering::Release);
                break;
            }
        })?;
    Ok(())
}

#[cfg(windows)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible Unix signal installation API"
)]
fn install_signal_forwarder(_actor: ActorHandle) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;

    /// Writes a registry recording a foreign VVMX version, as a server built before a version bump
    /// would have left behind, and removes its uniquely named artifacts afterwards.
    struct ForeignRegistry {
        paths: RuntimePaths,
    }

    impl ForeignRegistry {
        fn write(name_prefix: &str, version: u16, pid: u32) -> Self {
            let name = unique_fixture_name(name_prefix);
            let paths = RuntimePaths::for_session(&name).unwrap();
            let body = format!(
                "{{\"schema\":2,\"name\":\"{name}\",\"pid\":{pid},\
                 \"instance_nonce\":\"{}\",\"vvmx_version\":{version}}}",
                "01".repeat(32)
            );
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&paths.registry)
                .unwrap();
            file.write_all(body.as_bytes()).unwrap();
            Self { paths }
        }
    }

    impl Drop for ForeignRegistry {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.paths.registry);
            self.paths.remove_stale_endpoints();
        }
    }

    fn unique_fixture_name(prefix: &str) -> String {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).unwrap();
        format!("{prefix}-{:032x}", u128::from_ne_bytes(random))
    }

    fn mismatch() -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, ipc::VERSION_MISMATCH)
    }

    #[test]
    fn version_mismatch_names_the_stale_session_server() {
        let fixture = ForeignRegistry::write("vvmx-mismatch-fixture", ipc::VERSION - 1, 424_242);
        let described = describe_peer_version(&fixture.paths, mismatch()).to_string();
        assert!(described.starts_with(ipc::VERSION_MISMATCH), "{described}");
        assert!(described.contains("PID 424242"), "{described}");
        assert!(
            described.contains(&format!("VVMX v{}", ipc::VERSION - 1)),
            "{described}"
        );
        assert!(
            described.contains(&format!("this build speaks VVMX v{}", ipc::VERSION)),
            "{described}"
        );
    }

    #[test]
    fn version_mismatch_without_a_registry_still_reports_this_build() {
        let name = unique_fixture_name("vvmx-absent-fixture");
        let paths = RuntimePaths::for_session(&name).unwrap();
        let described = describe_peer_version(&paths, mismatch()).to_string();
        assert!(described.starts_with(ipc::VERSION_MISMATCH), "{described}");
        assert!(!described.contains("PID"), "{described}");
        assert!(
            described.contains(&format!("this build speaks VVMX v{}", ipc::VERSION)),
            "{described}"
        );
    }

    #[test]
    fn unrelated_handshake_errors_are_left_alone() {
        let fixture = ForeignRegistry::write("vvmx-passthrough-fixture", ipc::VERSION - 1, 7);
        let original = io::Error::new(io::ErrorKind::InvalidData, "bad VVMX magic");
        let described = describe_peer_version(&fixture.paths, original).to_string();
        assert_eq!(described, "bad VVMX magic");
    }

    // A parallel test spawning a child can briefly retain a copy of the listener
    // until exec. Require the same refusal as orphan cleanup before testing it.
    fn wait_for_refusal(endpoint: &Path) {
        for _ in 0..100 {
            match UnixStream::connect(endpoint) {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => return,
                Err(error) => panic!("could not probe the stale socket: {error}"),
                Ok(_) => thread::sleep(Duration::from_millis(1)),
            }
        }
        panic!("staged endpoint remained connectable after its listener closed");
    }

    /// Leave a socket behind as a server killed without cleanup would.
    fn leave_stale_endpoint(paths: &RuntimePaths) -> Option<()> {
        match UnixListener::bind(&paths.socket) {
            Ok(listener) => {
                drop(listener);
                wait_for_refusal(&paths.socket);
                Some(())
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping stale-endpoint socket test: {error}");
                None
            }
            Err(error) => panic!("could not stage a stale session endpoint: {error}"),
        }
    }

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn orphaned_presenter_cleanup_requires_an_unserved_socket() {
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("media");
        let listener = UnixListener::bind(&endpoint).unwrap();
        // Model a child holding the socket open after the original handle closes.
        let inherited = listener.try_clone().unwrap();
        drop(listener);
        assert_eq!(
            platform::reclaim_orphan_presenter(&endpoint)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AddrInUse
        );
        drop(inherited);
        wait_for_refusal(&endpoint);
        platform::reclaim_orphan_presenter(&endpoint).unwrap();
        assert!(!endpoint.exists());
        fs::write(&endpoint, b"keep").unwrap();
        assert_eq!(
            platform::reclaim_orphan_presenter(&endpoint)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&endpoint).unwrap(), b"keep");
    }

    #[test]
    fn a_dead_session_recorded_by_another_version_is_reclaimed() {
        let fixture = ForeignRegistry::write("vvmx-reclaim-fixture", ipc::VERSION - 1, dead_pid());
        let Some(()) = leave_stale_endpoint(&fixture.paths) else {
            return;
        };
        assert!(!platform::session_is_connectable(&fixture.paths.socket));

        clean_stale(&fixture.paths).expect("a dead foreign session must not block startup");

        // Both the unusable registry and the endpoint nobody answers on are gone, so the very
        // next bind succeeds instead of leaving every client to report "connection refused".
        assert!(!fixture.paths.artifacts_exist());
        SessionListener::bind(&fixture.paths.socket).unwrap();
    }

    #[test]
    fn a_live_session_recorded_by_another_version_is_never_reclaimed() {
        let fixture = ForeignRegistry::write(
            "vvmx-live-foreign-fixture",
            ipc::VERSION - 1,
            std::process::id(),
        );
        let Some(()) = leave_stale_endpoint(&fixture.paths) else {
            return;
        };

        let error = clean_stale(&fixture.paths).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        let described = error.to_string();
        assert!(
            described.contains(&format!("PID {}", std::process::id())),
            "{described}"
        );
        assert!(
            described.contains(&format!("VVMX v{}", ipc::VERSION - 1)),
            "{described}"
        );
        assert!(
            fixture.paths.registry.exists(),
            "a running owner's registry must survive"
        );
    }
}
