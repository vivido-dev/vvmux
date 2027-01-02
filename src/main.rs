/// mimalloc instead of the system allocator for the whole application.
///
/// Measured with `cargo bench --bench terminal_ingest` on macOS arm64: pane-output ingest, the
/// session daemon's hot path, ran 5 to 9 percent faster on log, colored, and wide-character output
/// and unchanged on full-screen redraws. Only the binary sets an allocator; the `vvmux_terminal`
/// library leaves that choice to its embedder.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod agent;
mod agent_drive;
mod alt_read;
mod api;
mod automation;
mod capture_media;
mod client;
mod client_input;
mod config;
mod config_watch;
mod document_input;
#[cfg(feature = "server-capability")]
mod gateway;
mod host_probe;
mod ipc;
mod layout;
mod layout_file;
mod lease;
mod logging;
mod media;
mod media_trace;
mod metrics;
mod notify;
mod plan;
mod platform;
mod plugin;
mod plugin_component;
mod plugin_integration;
mod plugin_supervisor;
mod record;
mod region;
mod runtime;
mod screen;
mod search;
mod server;
mod session;
mod session_state;
mod tab_view;
mod theme;
mod update;

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "vvmux",
    version,
    about = "A detachable Vivid-aware terminal multiplexer"
)]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Print the release-matched vvmux automation skill.
    #[arg(long, global = true)]
    skill: bool,
    /// Append a diagnostic log to this file (off by default; also `VVMUX_LOG_FILE`). The session
    /// server it starts logs to the same file.
    #[arg(long, global = true, value_name = "PATH")]
    log_file: Option<PathBuf>,
    /// Verbosity of the diagnostic log (default debug; also `VVMUX_LOG_LEVEL`).
    #[arg(long, global = true, value_enum)]
    log_level: Option<logging::LogLevel>,
    #[command(subcommand)]
    command: Option<Box<Command>>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Emit machine-readable public API contracts.
    Api {
        #[command(subcommand)]
        command: api::ApiCommand,
    },
    /// Check for or install a signed vvmux release (Linux and macOS).
    Update {
        /// Report the selected release without replacing the executable.
        #[arg(long)]
        check: bool,
    },
    /// Select the release stream used by `vvmux update`.
    Channel {
        #[command(subcommand)]
        command: update::ChannelCommand,
    },
    /// Create a new session.
    New {
        #[arg(short = 's', long = "session", default_value = "default")]
        session: String,
        #[arg(short = 'd', long)]
        detached: bool,
        /// Startup layout name from the config layouts directory, or a TOML path.
        #[arg(long)]
        layout: Option<String>,
    },
    /// Attach to an existing session by exact name.
    Attach {
        #[arg(short = 't', long = "target", default_value = "default")]
        target: String,
        /// Require the exact `session_instance` reported by `msg layout`.
        #[arg(long)]
        expect_instance: Option<String>,
        /// Attach directly to one pane instead of the complete session UI.
        #[arg(long, conflicts_with = "alias")]
        pane_id: Option<u64>,
        /// Attach directly to the pane whose live agent owns this alias.
        #[arg(long, conflicts_with = "pane_id")]
        alias: Option<crate::agent::AgentAlias>,
        /// Detach every other client before attaching.
        #[arg(short = 'd', long)]
        replace: bool,
        /// Claim exclusive playback and host services. Other Vivid clients keep shared images
        /// and rasters. By default the first media-capable client takes the role.
        #[arg(long, conflicts_with = "no_media")]
        media: bool,
        /// Opt out of all media, including shared images and rasters.
        #[arg(long)]
        no_media: bool,
        /// Watch without sending input: keys, mouse, and actions from this client are ignored.
        #[arg(short = 'r', long)]
        read_only: bool,
        /// Where this terminal alone shows the tab list, instead of where the session has it.
        /// `Ctrl-b T` then cycles only this terminal.
        #[arg(long, value_enum, conflicts_with_all = ["pane_id", "alias"])]
        tab_view: Option<tab_view::TabView>,
    },
    /// List live sessions owned by this user.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Check registry identity, IPC responsiveness, attachment, queues, and revisions.
    Doctor {
        #[arg(short = 't', long = "target", default_value = "default")]
        target: String,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// Write an atomic, privacy-preserving diagnostic ZIP.
    DebugBundle {
        #[arg(short = 't', long = "target", default_value = "default")]
        target: String,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        include_grid: bool,
        #[arg(long)]
        include_text: bool,
        #[arg(long)]
        include_logs: bool,
    },
    /// Terminate a session and all of its panes.
    KillSession {
        #[arg(short = 't', long = "target")]
        target: String,
        /// Require the exact `session_instance` reported by `msg layout`.
        #[arg(long)]
        expect_instance: Option<String>,
    },
    /// Control and inspect individual panes in a running session.
    Msg {
        #[arg(short = 't', long = "target")]
        target: Option<String>,
        /// Target the pane whose agent carries this name, instead of `--pane-id`.
        ///
        /// Declared once here rather than per subcommand: which pane a request addresses is a
        /// property of the request, not of the verb, and the server resolves all three forms
        /// (pane ID, agent name, focused pane) in one place. Named `--alias` because `--agent`
        /// already means an agent *kind* on `report-agent`.
        #[arg(long, global = true)]
        alias: Option<crate::agent::AgentAlias>,
        /// Target the pane carrying this name, instead of `--pane-id`.
        ///
        /// Global for the same reason `--alias` is. Unlike an agent name, a pane name survives a
        /// server restart, so it is the form to use in anything saved or re-run: pane IDs are
        /// reassigned when a session is restored from its snapshot.
        #[arg(long, global = true)]
        pane_name: Option<crate::layout::PaneName>,
        /// Refuse the request unless the target pane's screen sequence is still this.
        ///
        /// Closes the race between reading state and acting on it: a screen that changed since the
        /// caller looked is a different screen, and typing into a dialog that already closed is
        /// worse than being told so.
        #[arg(long, global = true)]
        expect_screen: Option<u64>,
        /// Refuse the request unless the session sequence is still this.
        #[arg(long, global = true)]
        expect_session: Option<u64>,
        /// Refuse the request unless the layout sequence is still this.
        #[arg(long, global = true)]
        expect_layout: Option<u64>,
        /// Apply this request at most once, however many times it is sent.
        ///
        /// A retry after a lost reply cannot otherwise tell "never arrived" from "the answer did
        /// not come back", and pressing Enter twice is not pressing it once. Mutating methods only.
        #[arg(long, global = true)]
        idempotency_key: Option<String>,
        /// Act under this lease, when another caller holds the pane.
        #[arg(long, global = true)]
        lease: Option<String>,
        #[command(subcommand)]
        command: Box<automation::MsgCommand>,
    },
    /// Reconstruct terminal and layout state from a recording, without running anything.
    ///
    /// Deliberately not a re-execution: a recording is evidence about a session that already ran,
    /// and running its commands again would be a different session with different side effects.
    Replay {
        /// The recording to read.
        file: PathBuf,
        /// Reconstruct only this pane.
        #[arg(long)]
        pane_id: Option<u64>,
    },
    /// Install, inspect, and invoke user plugins.
    Plugin {
        #[command(subcommand)]
        command: plugin::PluginCommand,
    },
    /// Run the authenticated loopback VVWS/1 session gateway, or connect mode
    /// (`--connect`) which opens no listener and serves through a VVTUN/2 WebSocket tunnel.
    #[cfg(feature = "server-capability")]
    Serve {
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        #[arg(long = "allow-origin")]
        allow_origins: Vec<String>,
        #[arg(long)]
        auth_file: Option<PathBuf>,
        #[arg(long)]
        connect: Option<String>,
        /// Confirm that the public gateway can observe terminal and media content.
        #[arg(long)]
        acknowledge_content_visible_gateway: bool,
        #[arg(long = "allow-account")]
        allow_accounts: Vec<String>,
        #[arg(long)]
        allow_kill: bool,
        /// Serve phones through the program at standard input and output, and end with it.
        #[arg(long, requires = "connect")]
        mobile_stdio: bool,
        /// Hosted machine carrier. Auto uses WebSocket through the public TLS edge.
        #[arg(long, value_enum, default_value = "auto")]
        tunnel_carrier: gateway::tunnel::TunnelCarrier,
        #[arg(long)]
        identity_file: Option<PathBuf>,
        #[arg(long, hide = true)]
        tunnel_heartbeat_ms: Option<u64>,
        #[arg(long, hide = true)]
        tunnel_miss_limit: Option<u32>,
        #[arg(long, hide = true)]
        tunnel_handshake_timeout_ms: Option<u64>,
    },
    /// Enroll this machine with a hosted vvmux service.
    #[cfg(feature = "server-capability")]
    Cloud {
        #[command(subcommand)]
        command: CloudCommand,
    },
    /// Manage the network gateway authentication token.
    #[cfg(feature = "server-capability")]
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    #[command(name = "__server", hide = true)]
    Server {
        // Session names may start with a hyphen, and the launcher passes them as they are.
        #[arg(long, allow_hyphen_values = true)]
        session: String,
        #[arg(long)]
        layout: Option<PathBuf>,
        #[arg(long, conflicts_with = "layout")]
        fallback_layout: Option<PathBuf>,
        #[arg(long, hide = true)]
        ready_handle: Option<usize>,
    },
    #[cfg(windows)]
    #[command(name = "__console-self-test", hide = true)]
    ConsoleSelfTest,
}

#[cfg(feature = "server-capability")]
#[derive(Debug, Subcommand)]
enum CloudCommand {
    /// Register this machine with a hosted vvmux service.
    ///
    /// Generates an Ed25519 identity, submits the public key under a one-time
    /// code from the service's website, and stores the private key in an
    /// owner-only file. The private key never leaves the machine.
    Enroll {
        /// The deployment's bare URL: a scheme and host, optionally with a port.
        #[arg(long)]
        server: String,
        /// Read the enrollment code from this file, or from stdin when PATH is `-`.
        /// Without this option, read it from a no-echo terminal prompt.
        #[arg(long, value_name = "PATH")]
        code_file: Option<PathBuf>,
        #[arg(long)]
        identity_file: Option<PathBuf>,
    },
}

#[cfg(feature = "server-capability")]
#[derive(Debug, Subcommand)]
enum TokenCommand {
    /// Create a 256-bit bearer token, printing the token exactly once.
    Create {
        #[arg(long)]
        rotate: bool,
        #[arg(long)]
        auth_file: Option<PathBuf>,
    },
    /// Create an automation-only token that cannot attach a terminal.
    ///
    /// The bearer token is all-or-nothing: anything holding it can attach and drive the session as
    /// a user. A scoped token is for an agent, and carries only the automation authority it needs
    /// — `automation-read` runs observations, `automation-input` also runs mutations. Printed
    /// exactly once.
    CreateScoped {
        #[arg(long, value_enum, required = true, value_delimiter = ',')]
        scope: Vec<gateway::auth::TokenScope>,
        /// A note naming who this was issued to, shown by `token list`. Never a secret.
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        auth_file: Option<PathBuf>,
    },
}

#[cfg(not(windows))]
fn main() {
    main_entry();
}

// clap's generated parser visits the complete nested automation/plugin command tree. Windows gives
// the process main thread a much smaller stack than the worker-thread default, so keep that parser
// off the 1 MiB startup stack as the additive command surface grows.
#[cfg(windows)]
fn main() {
    let worker = std::thread::Builder::new()
        .name("vvmux-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(main_entry)
        .unwrap_or_else(|error| {
            eprintln!("vvmux: unable to start main worker: {error}");
            std::process::exit(1);
        });
    if let Err(panic) = worker.join() {
        std::panic::resume_unwind(panic);
    }
}

fn main_entry() {
    // Capture entry before clap or the logger starts. The wall timestamp aligns an external
    // process launcher with entry; intra-process intervals use the monotonic clock.
    let entered = std::time::SystemTime::now();
    let start = std::time::Instant::now();
    let cli = Cli::parse();
    let parsed = start.elapsed();
    let result = run(cli);
    log::trace!(event = "process.timing",
        entered_unix_us = u64::try_from(entered.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros()).unwrap_or(u64::MAX),
        parse_ns = u64::try_from(parsed.as_nanos()).unwrap_or(u64::MAX),
        elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        "process timing");
    if let Err(error) = result {
        log::error!(
            event = "process.exit.failure",
            error:% = error,
            kind:? = error.kind();
            "exiting with error"
        );
        eprintln!("vvmux: {error}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> io::Result<()> {
    let role = match cli.command.as_deref() {
        Some(Command::Server { .. }) => "server",
        _ => "client",
    };
    logging::init(cli.log_file.as_deref(), cli.log_level, role);
    // Only the subcommand: argument values can carry pane input, plugin payloads, and paths.
    if log::log_enabled!(log::Level::Debug) {
        let subcommand = <Cli as clap::CommandFactory>::command()
            .try_get_matches_from(std::env::args_os())
            .ok()
            .and_then(|matches| matches.subcommand_name().map(str::to_owned));
        log::debug!(event = "process.start", subcommand:? = subcommand; "process started");
    }
    if cli.skill {
        print!("{}", include_str!("../skills/vvmux/SKILL.md"));
        return Ok(());
    }
    match cli.command.map(|command| *command) {
        None => client::attach(
            "default",
            client::JoinOptions::default(),
            None,
            true,
            ipc::AttachmentTarget::Session,
            cli.config.as_deref(),
        ),
        Some(Command::New {
            session,
            detached,
            layout,
        }) => {
            runtime::validate_session_name(&session)?;
            client::create_detached(&session, cli.config.as_deref(), layout.as_deref())?;
            if detached {
                println!("created vvmux session {session}");
                Ok(())
            } else {
                client::attach(
                    &session,
                    client::JoinOptions::default(),
                    None,
                    false,
                    ipc::AttachmentTarget::Session,
                    cli.config.as_deref(),
                )
            }
        }
        Some(Command::Attach {
            target,
            expect_instance,
            pane_id,
            alias,
            replace,
            media,
            no_media,
            read_only,
            tab_view,
        }) => {
            runtime::validate_session_name(&target)?;
            let attachment = match (pane_id, alias) {
                (Some(pane_id), None) => ipc::AttachmentTarget::Pane { pane_id },
                (None, Some(alias)) => ipc::AttachmentTarget::Agent { alias },
                (None, None) => ipc::AttachmentTarget::Session,
                (Some(_), Some(_)) => unreachable!("clap rejects conflicting attachment targets"),
            };
            let join = client::JoinOptions {
                replace,
                media: match (media, no_media) {
                    (true, _) => ipc::MediaRequest::Claim,
                    (false, true) => ipc::MediaRequest::Never,
                    (false, false) => ipc::MediaRequest::IfVacant,
                },
                read_only,
                tab_view,
            };
            client::attach(
                &target,
                join,
                expect_instance.as_deref(),
                false,
                attachment,
                cli.config.as_deref(),
            )
        }
        Some(Command::List { json }) => list_sessions(json),
        Some(Command::Doctor { target, json }) => doctor(&target, json),
        Some(Command::DebugBundle {
            target,
            output,
            include_grid,
            include_text,
            include_logs,
        }) => debug_bundle(&target, &output, include_grid, include_text, include_logs),
        Some(Command::KillSession {
            target,
            expect_instance,
        }) => {
            runtime::validate_session_name(&target)?;
            client::kill(&target, expect_instance.as_deref())
        }
        Some(Command::Msg {
            target,
            alias,
            pane_name,
            expect_screen,
            expect_session,
            expect_layout,
            idempotency_key,
            lease,
            command,
        }) => automation::run(
            target.as_deref(),
            automation::RequestOptions {
                alias,
                pane_name,
                lease,
                expect: crate::ipc::ExpectedState {
                    screen_sequence: expect_screen,
                    session_sequence: expect_session,
                    layout_sequence: expect_layout,
                },
                idempotency_key,
            },
            *command,
        ),
        Some(Command::Replay { file, pane_id }) => {
            let replayed = record::replay(&file, pane_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&replayed).map_err(io::Error::other)?
            );
            Ok(())
        }
        Some(Command::Plugin { command }) => plugin::run(command),
        Some(Command::Api { command }) => api::run(command),
        Some(Command::Update { check }) => update::run(check),
        Some(Command::Channel { command }) => update::channel(command),
        #[cfg(feature = "server-capability")]
        Some(Command::Serve {
            listen,
            allow_origins,
            auth_file,
            connect,
            acknowledge_content_visible_gateway,
            allow_accounts,
            allow_kill,
            mobile_stdio,
            tunnel_carrier,
            identity_file,
            tunnel_heartbeat_ms,
            tunnel_miss_limit,
            tunnel_handshake_timeout_ms,
        }) => {
            let config = config::Config::load(cli.config.as_deref())?;
            if let Some(connect) = connect {
                if listen.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--connect and --listen are mutually exclusive",
                    ));
                }
                let identity_file =
                    identity_file.or(gateway::identity::default_identity_path().ok());
                let identity_file = identity_file.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "no identity file; run `vvmux cloud enroll` first",
                    )
                })?;
                gateway::tunnel::run_connect(
                    config,
                    cli.config,
                    gateway::tunnel::ConnectOptions {
                        url: connect,
                        identity_file,
                        acknowledge_content_visible_gateway,
                        allow_accounts,
                        allow_kill,
                        mobile_stdio,
                        carrier: tunnel_carrier,
                        heartbeat: tunnel_heartbeat_ms.map(std::time::Duration::from_millis),
                        miss_limit: tunnel_miss_limit,
                        handshake_timeout: tunnel_handshake_timeout_ms
                            .map(std::time::Duration::from_millis),
                    },
                )
            } else {
                gateway::run(
                    config,
                    cli.config,
                    gateway::ServeOverrides {
                        listen,
                        allowed_origins: allow_origins,
                        auth_file,
                    },
                )
            }
        }
        #[cfg(feature = "server-capability")]
        Some(Command::Cloud { command }) => match command {
            CloudCommand::Enroll {
                server,
                code_file,
                identity_file,
            } => {
                let path = identity_file
                    .or(gateway::identity::default_identity_path().ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "no configuration directory")
                    })?;
                let reservation = gateway::identity::IdentityReservation::new(&path)?;
                let code = gateway::identity::read_enrollment_code(code_file.as_deref())?;
                let identity = gateway::identity::MachineIdentity::new_random()?;
                gateway::identity::enroll(&server, &code, &identity.public_key())?;
                reservation.store(&identity)?;
                println!("enrolled machine {} with {}", identity.machine_id(), server);
                println!(
                    "start the gateway with `vvmux serve --connect {server} --acknowledge-content-visible-gateway`"
                );
                Ok(())
            }
        },
        #[cfg(feature = "server-capability")]
        Some(Command::Token { command }) => match command {
            TokenCommand::Create { rotate, auth_file } => {
                let config = config::Config::load(cli.config.as_deref())?;
                let path = auth_file.as_deref().or(config.server.auth_file.as_deref());
                let token = gateway::auth::create_token(path, rotate)?;
                println!("{}", token.as_str());
                Ok(())
            }
            TokenCommand::CreateScoped {
                scope,
                label,
                auth_file,
            } => {
                let config = config::Config::load(cli.config.as_deref())?;
                let path = auth_file.as_deref().or(config.server.auth_file.as_deref());
                let token = gateway::auth::create_scoped_token(path, scope, label)?;
                println!("{}", token.as_str());
                Ok(())
            }
        },
        Some(Command::Server {
            session,
            layout,
            fallback_layout,
            ready_handle,
        }) => {
            runtime::validate_session_name(&session)?;
            let layout = layout
                .map(layout_file::StartupLayout::Explicit)
                .or_else(|| fallback_layout.map(layout_file::StartupLayout::Fallback));
            server::run(session, cli.config, layout, ready_handle)
        }
        #[cfg(windows)]
        Some(Command::ConsoleSelfTest) => platform::console_restoration_self_test(),
    }
}

/// Print every running session, usable or not.
///
/// A server from another vvmux version is reported from its registry alone. Connecting to it could
/// only repeat that the versions differ.
fn list_sessions(json_output: bool) -> io::Result<()> {
    let mut sessions = Vec::new();
    for registry in runtime::session_inventory()? {
        let state = if registry.compatible() {
            server::probe(&registry.name)
        } else {
            Err(server::version_mismatch(Some((
                registry.pid,
                registry.vvmx_version,
            ))))
        };
        match state {
            Ok(()) => sessions.push(serde_json::json!({
                "name": registry.name,
                "pid": registry.pid,
                "instance_nonce": registry.instance_nonce,
                "vvmx_version": registry.vvmx_version,
                "responsive": true,
            })),
            Err(error) if json_output => sessions.push(serde_json::json!({
                "name": registry.name,
                "pid": registry.pid,
                "instance_nonce": registry.instance_nonce,
                "vvmx_version": registry.vvmx_version,
                "responsive": false,
                "error": error.to_string(),
            })),
            Err(error) => eprintln!(
                "vvmux: cannot use session {} (pid {}): {error}",
                registry.name, registry.pid
            ),
        }
    }
    if json_output {
        serde_json::to_writer(
            io::stdout().lock(),
            &serde_json::json!({
                "schema_version": 1,
                "client_vvmx_version": ipc::VERSION,
                "sessions": sessions,
            }),
        )
        .map_err(io::Error::other)?;
        println!();
    } else {
        for session in sessions {
            println!(
                "{}\tpid {}",
                session["name"].as_str().unwrap_or("?"),
                session["pid"]
            );
        }
    }
    Ok(())
}

fn doctor(target: &str, json_output: bool) -> io::Result<()> {
    runtime::validate_session_name(target)?;
    let registry = runtime::RuntimePaths::for_session(target)?.read_registry()?;
    let inspect =
        automation::request_json(target, ipc::AutomationMethod::SessionInspect, None, false)?;
    let clients = inspect["clients"].as_array().map_or(0, Vec::len);
    let pending_projections = inspect["pending"]["media_projections"]
        .as_u64()
        .unwrap_or(0);
    let report = serde_json::json!({
        "schema_version": 1,
        "status": if pending_projections == 0 { "ok" } else { "warning" },
        "target": target,
        "checks": {
            "registry_identity": "ok",
            "ipc_responsive": "ok",
            "attached_client": clients > 0,
            "attached_clients": clients,
            "pending_media_projections": pending_projections,
        },
        "registry": {
            "pid": registry.pid,
            "instance_nonce": registry.instance_nonce,
            "vvmx_version": registry.vvmx_version,
        },
        "session": inspect,
    });
    if json_output {
        serde_json::to_writer(io::stdout().lock(), &report).map_err(io::Error::other)?;
        println!();
    }
    Ok(())
}

fn debug_bundle(
    target: &str,
    output: &std::path::Path,
    include_grid: bool,
    include_text: bool,
    include_logs: bool,
) -> io::Result<()> {
    let diagnose = automation::request_json(
        target,
        ipc::AutomationMethod::Diagnose {
            pane_id: None,
            all_panes: true,
            trace_limit: if include_logs { 512 } else { 128 },
        },
        None,
        false,
    )?;
    let manifest = serde_json::json!({
        "schema_version": 1,
        "product": "vvmux",
        "target": target,
        "metadata_only_default": true,
        "included": {"grid": include_grid, "text": include_text, "logs": include_logs},
        "privacy": {
            "process_arguments": false,
            "environment": false,
            "credentials": false,
            "media_payloads": false,
            "frame_hashes": false,
            // A bundle is assembled from named entries, never by scanning a directory, so persisted
            // session state is excluded by construction. Declared anyway: the snapshot records
            // working directories and resumable agent session identity, and the pane-history file
            // records whatever scrolled past, so their absence is a promise worth stating in the
            // artifact rather than only in the code that builds it.
            "session_snapshot": false,
            "pane_history": false,
        },
    });
    let mut entries = vec![
        ("manifest.json".to_owned(), json_pretty(&manifest)?),
        ("diagnose.json".to_owned(), json_pretty(&diagnose)?),
    ];
    if include_grid || include_text {
        for pane in diagnose["panes"].as_array().into_iter().flatten() {
            let Some(pane_id) = pane["pane"]["pane_id"].as_u64() else {
                continue;
            };
            if include_grid {
                let grid = automation::request_json(
                    target,
                    ipc::AutomationMethod::GetGrid {
                        start_line: None,
                        row_count: None,
                        since_screen: None,
                    },
                    Some(pane_id),
                    false,
                )?;
                entries.push((
                    format!("content/pane-{pane_id}-grid.json"),
                    json_pretty(&grid)?,
                ));
            }
            if include_text {
                let text = automation::request_json(
                    target,
                    ipc::AutomationMethod::GetText {
                        rows: None,
                        source: ipc::TextSource::Visible,
                    },
                    Some(pane_id),
                    false,
                )?;
                entries.push((
                    format!("content/pane-{pane_id}.txt"),
                    text.as_str().unwrap_or_default().as_bytes().to_vec(),
                ));
            }
        }
    }
    write_stored_zip(output, &entries)?;
    println!("{}", output.display());
    Ok(())
}

fn json_pretty(value: &serde_json::Value) -> io::Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(io::Error::other)
}

fn write_stored_zip(path: &std::path::Path, entries: &[(String, Vec<u8>)]) -> io::Result<()> {
    #[cfg(unix)]
    use std::fs::OpenOptions;
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;

    if path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("diagnostic bundle already exists: {}", path.display()),
        ));
    }
    let temporary = path.with_extension(format!("zip.{}.tmp", std::process::id()));
    #[cfg(unix)]
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temporary)?;
    #[cfg(windows)]
    let mut file = platform::create_secure_windows_registry_file(&temporary)?;
    let result = (|| {
        let mut central = Vec::new();
        let mut offset = 0_u32;
        for (name, bytes) in entries {
            let name = name.as_bytes();
            let name_length = u16::try_from(name.len()).map_err(|_out_of_range| {
                io::Error::new(io::ErrorKind::InvalidInput, "ZIP name is too long")
            })?;
            let size = u32::try_from(bytes.len()).map_err(|_out_of_range| {
                io::Error::new(io::ErrorKind::InvalidInput, "ZIP entry exceeds 4 GiB")
            })?;
            let crc = crc32(bytes);
            let mut local = Vec::with_capacity(30 + name.len());
            local.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            local.extend_from_slice(&20_u16.to_le_bytes());
            local.extend_from_slice(&[0; 8]);
            local.extend_from_slice(&crc.to_le_bytes());
            local.extend_from_slice(&size.to_le_bytes());
            local.extend_from_slice(&size.to_le_bytes());
            local.extend_from_slice(&name_length.to_le_bytes());
            local.extend_from_slice(&0_u16.to_le_bytes());
            local.extend_from_slice(name);
            file.write_all(&local)?;
            file.write_all(bytes)?;

            central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            central.extend_from_slice(&20_u16.to_le_bytes());
            central.extend_from_slice(&20_u16.to_le_bytes());
            central.extend_from_slice(&[0; 8]);
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&name_length.to_le_bytes());
            central.extend_from_slice(&[0; 12]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name);
            offset = offset
                .checked_add(
                    u32::try_from(local.len() + bytes.len()).map_err(|_out_of_range| {
                        io::Error::new(io::ErrorKind::InvalidInput, "ZIP archive exceeds 4 GiB")
                    })?,
                )
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "ZIP archive exceeds 4 GiB")
                })?;
        }
        file.write_all(&central)?;
        let central_size = u32::try_from(central.len()).map_err(|_out_of_range| {
            io::Error::new(io::ErrorKind::InvalidInput, "ZIP index is too large")
        })?;
        let count = u16::try_from(entries.len()).map_err(|_out_of_range| {
            io::Error::new(io::ErrorKind::InvalidInput, "too many ZIP entries")
        })?;
        file.write_all(&0x0605_4b50_u32.to_le_bytes())?;
        file.write_all(&[0; 4])?;
        file.write_all(&count.to_le_bytes())?;
        file.write_all(&count.to_le_bytes())?;
        file.write_all(&central_size.to_le_bytes())?;
        file.write_all(&offset.to_le_bytes())?;
        file.write_all(&0_u16.to_le_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0_u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {

    /// Parse a command line on a stack large enough for the whole clap tree.
    ///
    /// The same reason `main` uses a worker thread on Windows: clap's generated parser visits every
    /// nested subcommand, and libtest's per-test stack is smaller than a worker thread's default.
    /// A test that overflows here is reporting the parser's depth, not a bug in the command it was
    /// checking, so the depth is given room rather than the tests being made to avoid it.
    fn parse<const N: usize>(arguments: [&'static str; N]) -> Result<Cli, clap::Error> {
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(move || Cli::try_parse_from(arguments))
            .expect("test parser thread")
            .join()
            .expect("test parser thread panicked")
    }
    use super::*;

    #[test]
    fn attach_detach_other_flag_defaults_to_default_session() {
        let cli = parse(["vvmux", "attach", "-d"]).unwrap();
        let Some(command) = cli.command else {
            panic!("attach command was not parsed");
        };
        let Command::Attach {
            target,
            pane_id,
            alias,
            replace,
            ..
        } = *command
        else {
            panic!("parsed command was not attach");
        };
        assert_eq!(target, "default");
        assert_eq!(pane_id, None);
        assert_eq!(alias, None);
        assert!(replace);
    }

    #[test]
    fn attach_media_and_read_only_flags_parse_and_conflict() {
        let cli = parse(["vvmux", "attach", "--media", "-r"]).unwrap();
        let Some(command) = cli.command else {
            panic!("attach command was not parsed");
        };
        let Command::Attach {
            media,
            no_media,
            read_only,
            ..
        } = *command
        else {
            panic!("parsed command was not attach");
        };
        assert!(media && !no_media && read_only);
        parse(["vvmux", "attach", "--no-media"]).unwrap();
        parse(["vvmux", "attach", "--media", "--no-media"]).unwrap_err();
    }

    #[test]
    fn attach_tab_view_parses_and_is_refused_for_a_single_pane() {
        let cli = parse(["vvmux", "attach", "--tab-view", "hidden"]).unwrap();
        let Some(command) = cli.command else {
            panic!("attach command was not parsed");
        };
        let Command::Attach { tab_view, .. } = *command else {
            panic!("parsed command was not attach");
        };
        assert_eq!(tab_view, Some(crate::tab_view::TabView::Hidden));
        parse(["vvmux", "attach", "--tab-view", "sideways"]).unwrap_err();
        // One pane over the whole terminal has no tab list to place.
        parse(["vvmux", "attach", "--tab-view", "top", "--pane-id", "1"]).unwrap_err();
        parse(["vvmux", "attach", "--tab-view", "top", "--alias", "coder"]).unwrap_err();
    }

    #[test]
    fn attach_detach_other_flag_accepts_an_explicit_target() {
        let cli = parse(["vvmux", "attach", "-d", "-t", "work"]).unwrap();
        let Some(command) = cli.command else {
            panic!("attach command was not parsed");
        };
        let Command::Attach {
            target, replace, ..
        } = *command
        else {
            panic!("parsed command was not attach");
        };
        assert_eq!(target, "work");
        assert!(replace);
    }

    #[test]
    fn attach_without_detach_other_keeps_replacement_disabled() {
        let cli = parse(["vvmux", "attach"]).unwrap();
        let Some(command) = cli.command else {
            panic!("attach command was not parsed");
        };
        let Command::Attach {
            target, replace, ..
        } = *command
        else {
            panic!("parsed command was not attach");
        };
        assert_eq!(target, "default");
        assert!(!replace);
    }

    #[test]
    fn parses_pane_automation_commands_and_enforces_cli_bounds() {
        parse(["vvmux", "attach", "-t", "work", "--pane-id", "7"]).unwrap();
        parse(["vvmux", "attach", "-t", "work", "--alias", "reviewer"]).unwrap();
        parse([
            "vvmux",
            "attach",
            "-t",
            "work",
            "--pane-id",
            "7",
            "--alias",
            "reviewer",
        ])
        .unwrap_err();
        parse(["vvmux", "api", "schema", "--json"]).unwrap();
        parse(["vvmux", "channel", "set", "preview"]).unwrap();
        parse(["vvmux", "update", "--check"]).unwrap();
        parse([
            "vvmux",
            "msg",
            "--target",
            "agent",
            "get-grid",
            "--start-line",
            "-5",
            "--row-count",
            "5",
            "--pane-id",
            "7",
        ])
        .unwrap();
        parse(["vvmux", "msg", "key", "Enter", "--repeat", "1001"]).unwrap_err();
        parse(["vvmux", "msg", "get-grid", "--start-line", "0"]).unwrap_err();
        parse(["vvmux", "msg", "wait", "screen-stable", "--quiet", "25h"]).unwrap_err();
        parse(["vvmux", "msg", "inspect-media", "--pane-id", "7"]).unwrap();
        parse(["vvmux", "msg", "sync-input", "--on"]).unwrap();
        parse(["vvmux", "msg", "sync-input", "--off"]).unwrap();
        parse(["vvmux", "msg", "sync-input"]).unwrap_err();
        parse(["vvmux", "msg", "sync-input", "--on", "--off"]).unwrap_err();
        parse(["vvmux", "msg", "action", "toggle-zoom", "--pane-id", "7"]).unwrap();
        parse(["vvmux", "--skill"]).unwrap();
        parse(["vvmux", "plugin", "catalog", "--target", "work", "--json"]).unwrap();
        parse(["vvmux", "plugin", "catalog", "--json"]).unwrap_err();
        parse([
            "vvmux",
            "plugin",
            "invoke",
            "dev.example/run",
            "--target",
            "work",
        ])
        .unwrap();
        parse(["vvmux", "plugin", "invoke", "dev.example/run"]).unwrap_err();
        parse([
            "vvmux",
            "plugin",
            "pane",
            "open",
            "dev.example/dashboard",
            "--target",
            "work",
        ])
        .unwrap();
        parse(["vvmux", "plugin", "pane", "open", "dev.example/dashboard"]).unwrap_err();
        parse([
            "vvmux",
            "msg",
            "report-agent",
            "--agent",
            "opencode",
            "--state",
            "working",
            "--source",
            "opencode-plugin",
            "--sequence",
            "42",
            "--pane-id",
            "7",
        ])
        .unwrap();
        parse([
            "vvmux",
            "msg",
            "report-agent",
            "--agent",
            "opencode",
            "--state",
            "done",
            "--source",
            "opencode-plugin",
            "--sequence",
            "42",
            "--pane-id",
            "7",
        ])
        .unwrap_err();
        parse([
            "vvmux",
            "msg",
            "clear-agent-report",
            "--source",
            "opencode-plugin",
            "--sequence",
            "43",
            "--pane-id",
            "7",
        ])
        .unwrap();
        parse([
            "vvmux",
            "msg",
            "trace-media",
            "--pane-id",
            "7",
            "--follow",
            "--producer-id",
            "3",
            "--context-id",
            "4",
            "--surface-id",
            "8",
            "--track-id",
            "9",
            "--category",
            "recovery",
        ])
        .unwrap();
        parse(["vvmux", "msg", "trace-media", "--source-id", "9"]).unwrap_err();
        parse([
            "vvmux",
            "msg",
            "wait",
            "media",
            "--after-virtual",
            "4",
            "--after-outer",
            "9",
            "--pane-id",
            "7",
        ])
        .unwrap();
    }
}
