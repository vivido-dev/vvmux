//! Outbound machine tunnel client (`vvmux serve --connect`), VVTUN/2.
//!
//! The gateway dials out; it opens no listener. It authenticates with an enrolled
//! Ed25519 identity, holds one control tunnel, and dials one data leg per browser
//! socket on `open_leg`. The VVWS/1 and Vivid loops run on the legs through the
//! carrier-neutral seam of `transport.rs`, so everything the loopback gateway does
//! — list, create, attach, takeover, media — works identically over a tunnel.
//!
//! Liveness is two layers (VVTUN-1): server-originated WebSocket pings prove the
//! socket lives; gateway-originated application pings prove the state machine is
//! running. Three consecutive misses declare the peer dead. Reconnect uses
//! full-jittered exponential backoff and honors `Retry-After`.
//!
//! With `--mobile-stdio`, the gateway also offers mobile streams, and hands them
//! to the program that started it (see `mobile.rs`).

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use base64::Engine;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc};
use tokio_tungstenite::Connector;
use tokio_tungstenite::client_async_tls_with_config;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::{RETRY_AFTER, SEC_WEBSOCKET_PROTOCOL};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use super::identity::{self, MachineIdentity};
use super::mobile::{self, Channel};
use super::protocol::{MAX_FRAME_BYTES, VERSION as VVWS_VERSION};
use super::transport::{
    Frame, FrameSink, FrameStream, TungsteniteSink, TungsteniteStream, TunnelStream,
};
use super::{GatewayState, TunnelContext, vivid};

/// The control-tunnel subprotocol.
pub(crate) const TUNNEL_SUBPROTOCOL: &str = "vvtun.v2";
/// The same with mobile streams. A relay that does not know it selects [`TUNNEL_SUBPROTOCOL`].
const MOBILE_SUBPROTOCOL: &str = "vvtun.v2.mobile";

/// Largest tunnel control message, in bytes.
const CONTROL_MAX_BYTES: usize = 64 * 1024;
/// Most tunnel legs open at once; each carries one remote attachment.
const MAX_TUNNEL_LEGS: usize = 32;
/// Leg IDs remembered to reject replays of an already-used leg; once full, new legs are refused
/// with `capacity` until the tunnel reconnects.
const MAX_SEEN_LEG_IDS: usize = 4096;
/// Longest the tunnel handshake may take before the attempt is abandoned and retried.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// First reconnect backoff cap after the tunnel drops. Each failed attempt doubles the cap up to
/// [`RECONNECT_MAX`], and the actual delay is drawn with full jitter below it.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
/// Longest reconnect delay, so a long outage is retried at least once a minute.
const RECONNECT_MAX: Duration = Duration::from_mins(1);
/// How long requests that are being carried out may still take when the gateway ends.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default interval between tunnel heartbeats.
const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(30);
/// Default number of missed heartbeats before the peer is declared dead.
const DEFAULT_MISS_LIMIT: u32 = 3;

/// Options for `vvmux serve --connect`.
pub(crate) struct ConnectOptions {
    pub url: String,
    pub identity_file: PathBuf,
    pub acknowledge_content_visible_gateway: bool,
    pub allow_accounts: Vec<String>,
    pub allow_kill: bool,
    /// Whether the program at standard input and output serves phones.
    pub mobile_stdio: bool,
    pub carrier: TunnelCarrier,
    /// Test and diagnostic knobs; the defaults are the VVTUN/2 defaults.
    pub heartbeat: Option<Duration>,
    pub miss_limit: Option<u32>,
    pub handshake_timeout: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum TunnelCarrier {
    Auto,
    Websocket,
}

/// Strict VVTUN/2 server-to-gateway control frames.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ServerControl {
    Challenge {
        protocol: u16,
        nonce: String,
        hostname: String,
    },
    Authed {
        protocol: u16,
        server_version: String,
        #[serde(default)]
        reconnect_after_seconds: u64,
    },
    Ping {
        #[serde(default)]
        nonce: u64,
    },
    Pong {
        #[serde(default)]
        nonce: u64,
    },
    OpenLeg {
        leg_id: u64,
        kind: String,
        route: String,
        account: String,
        ticket: String,
        #[serde(default)]
        subprotocols: Vec<String>,
        /// Bytes per second. Mobile legs have it, and no others.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rate: Option<u64>,
    },
    SessionRequest {
        request_id: String,
        operation_id: String,
        owner: String,
        account: String,
        action: String,
        #[serde(default)]
        name: Option<String>,
    },
    CloseLeg {
        leg_id: u64,
        #[serde(default)]
        reason: String,
    },
    GoingAway {
        #[serde(default)]
        reason: String,
        #[serde(default)]
        reconnect_after_seconds: u64,
    },
}

/// Strict VVTUN/2 gateway-to-server control frames.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ClientControl {
    Auth {
        machine_id: String,
        signature: String,
    },
    SessionResult {
        request_id: String,
        result: serde_json::Value,
    },
    MachineStatus {
        vvmux_version: String,
        vvws_protocol: u16,
        capabilities: Vec<String>,
    },
    Ping {
        #[serde(default)]
        nonce: u64,
    },
    Pong {
        #[serde(default)]
        nonce: u64,
    },
    LegFailed {
        leg_id: u64,
        code: String,
    },
}

struct TunnelRunner {
    url: String,
    hostname: String,
    leg_url: String,
    carrier: TunnelCarrier,
    identity: MachineIdentity,
    state: GatewayState,
    allow_accounts: HashSet<String>,
    allow_kill: bool,
    heartbeat: Duration,
    miss_limit: u32,
    handshake_timeout: Duration,
    legs: Arc<Semaphore>,
    metadata: Arc<super::metadata::MetadataService>,
    mobile: Option<Arc<Channel>>,
}

struct ConnectEndpoints {
    control_url: String,
    hostname: String,
    leg_url: String,
    requires_content_acknowledgement: bool,
}

pub(crate) fn run_connect(
    config: crate::config::Config,
    config_path: Option<PathBuf>,
    options: ConnectOptions,
) -> io::Result<()> {
    let endpoints = split_urls(&options.url)?;
    if endpoints.requires_content_acknowledgement && !options.acknowledge_content_visible_gateway {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a public tunnel makes terminal and media content visible to the gateway; pass --acknowledge-content-visible-gateway to continue",
        ));
    }
    let state = super::build_state(config, config_path, HashSet::new(), None);
    let identity = MachineIdentity::load(&options.identity_file).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "could not load identity {}: {error}; run `vvmux cloud enroll` first",
                options.identity_file.display()
            ),
        )
    })?;
    // The relay keeps one tunnel per machine, so that two gateways would replace each other forever.
    let _lock = identity::lock(&options.identity_file)?;
    let (mobile, program_ended) = if options.mobile_stdio {
        let (channel, ended) = Channel::start(io::stdin(), io::stdout())?;
        channel.report(&serde_json::json!({
            "state": "ready",
            "machine_id": identity.machine_id(),
            "origin": endpoints.hostname,
        }));
        (Some(channel), Some(ended))
    } else {
        (None, None)
    };
    let runner = TunnelRunner {
        url: endpoints.control_url,
        hostname: endpoints.hostname,
        leg_url: endpoints.leg_url,
        carrier: options.carrier,
        identity,
        state,
        allow_accounts: options.allow_accounts.into_iter().collect(),
        allow_kill: options.allow_kill,
        heartbeat: options.heartbeat.unwrap_or(DEFAULT_HEARTBEAT),
        miss_limit: options.miss_limit.unwrap_or(DEFAULT_MISS_LIMIT),
        handshake_timeout: options.handshake_timeout.unwrap_or(HANDSHAKE_TIMEOUT),
        legs: Arc::new(Semaphore::new(MAX_TUNNEL_LEGS)),
        metadata: super::metadata::MetadataService::new(),
        mobile,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("vvmux-tunnel")
        .build()?;
    let result = runtime.block_on(async {
        tokio::select! {
            result = run_reconnect_loop(&runner) => result,
            () = ended(program_ended) => Ok(()),
        }
    });
    runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
    result
}

/// Waits for the end of the program that serves phones, if there is one.
async fn ended(program: Option<tokio::sync::oneshot::Receiver<()>>) {
    match program {
        // A dropped sender means the same.
        Some(program) => drop(program.await),
        None => std::future::pending().await,
    }
}

/// Validate a deployment base or an explicit WebSocket URL and derive
/// the VVTUN/2 WebSocket endpoints. HTTPS is the canonical public form.
fn split_urls(url: &str) -> io::Result<ConnectEndpoints> {
    let parsed = url::Url::parse(url).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid --connect URL: {error}"),
        )
    })?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--connect must not contain credentials, a query, or a fragment",
        ));
    }
    let (scheme, tls, base_only) = match parsed.scheme() {
        "https" => ("wss", true, true),
        "http" => ("ws", false, true),
        "wss" => ("wss", true, false),
        "ws" => ("ws", false, false),
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("--connect scheme must be https, wss, or loopback http/ws, got {other}"),
            ));
        }
    };
    let path = parsed.path();
    let valid_path = if base_only {
        path.is_empty() || path == "/"
    } else {
        path.is_empty() || path == "/" || path == "/t/v2/control"
    };
    if !valid_path {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--connect must be a deployment base or the exact /t/v2/control WebSocket endpoint",
        ));
    }
    let Some(host) = parsed.host_str() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--connect URL has no host",
        ));
    };
    let loopback = is_loopback_host(host);
    if !tls && !loopback {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "plaintext http/ws is accepted for loopback development only; use https:// across a host boundary",
        ));
    }
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "--connect URL has no port"))?;
    let authority = match parsed.host() {
        Some(url::Host::Ipv6(_)) if parsed.port().is_some() => format!("[{host}]:{port}"),
        Some(url::Host::Ipv6(_)) => format!("[{host}]"),
        Some(_) if parsed.port().is_some() => format!("{host}:{port}"),
        Some(_) => host.to_owned(),
        None => unreachable!("host_str was checked above"),
    };
    Ok(ConnectEndpoints {
        control_url: format!("{scheme}://{authority}/t/v2/control"),
        hostname: format!("{}://{authority}", if tls { "https" } else { "http" }),
        leg_url: format!("{scheme}://{authority}/t/v2/leg"),
        requires_content_acknowledgement: !loopback,
    })
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn full_jitter(cap: Duration) -> Duration {
    let cap_nanos = cap.as_nanos().min(u128::from(u64::MAX)) as u64;
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).expect("random backoff generation");
    let value = u64::from_ne_bytes(bytes);
    Duration::from_nanos(value % cap_nanos.saturating_add(1))
}

#[derive(Debug)]
struct TunnelAttemptError {
    error: io::Error,
    retry_after_seconds: Option<u64>,
}

impl From<io::Error> for TunnelAttemptError {
    fn from(error: io::Error) -> Self {
        Self {
            error,
            retry_after_seconds: None,
        }
    }
}

struct ConnectedTunnel {
    socket: TunnelStream,
    /// The subprotocol that the relay selected, which is one of those that were offered.
    subprotocol: Option<String>,
}

async fn run_reconnect_loop(runner: &TunnelRunner) -> io::Result<()> {
    let mut backoff_cap = RECONNECT_MIN;
    loop {
        let (completed, retry_after) = match run_tunnel_once(runner).await {
            Ok(outcome) => outcome,
            Err(failure) => {
                eprintln!("vvmux tunnel: {}", failure.error);
                (false, failure.retry_after_seconds)
            }
        };
        if completed {
            // A successful connection — even a short one — resets the backoff.
            backoff_cap = RECONNECT_MIN;
        }
        let delay = if let Some(seconds) = retry_after {
            RECONNECT_MAX.min(Duration::from_secs(seconds))
        } else {
            let delay = full_jitter(backoff_cap);
            backoff_cap = (backoff_cap * 2).min(RECONNECT_MAX);
            delay
        };
        tokio::time::sleep(delay).await;
    }
}

async fn run_tunnel_once(runner: &TunnelRunner) -> Result<(bool, Option<u64>), TunnelAttemptError> {
    match runner.carrier {
        TunnelCarrier::Auto | TunnelCarrier::Websocket => run_websocket_tunnel_once(runner).await,
    }
}

/// One tunnel lifetime. Returns `(completed, retry_after_hint)`.
async fn run_websocket_tunnel_once(
    runner: &TunnelRunner,
) -> Result<(bool, Option<u64>), TunnelAttemptError> {
    let mut offered = vec![TUNNEL_SUBPROTOCOL.to_owned()];
    if runner.mobile.is_some() {
        offered.insert(0, MOBILE_SUBPROTOCOL.to_owned());
    }
    let connected = connect_websocket(&runner.url, &offered, CONTROL_MAX_BYTES).await?;
    let mobile = runner
        .mobile
        .as_ref()
        .filter(|_| connected.subprotocol.as_deref() == Some(MOBILE_SUBPROTOCOL));
    let stream = connected.socket;

    let (mut sink, mut reader) = {
        let (sink, stream) = stream.split();
        (TungsteniteSink(sink), TungsteniteStream(stream))
    };

    // Handshake: challenge -> auth -> authed -> machine_status.
    let challenge = tokio::time::timeout(runner.handshake_timeout, read_control_frame(&mut reader))
        .await
        .map_err(|_elapsed| io::Error::other("initial challenge timed out"))??
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server closed before challenge",
            )
        })?;
    let ServerControl::Challenge {
        protocol,
        nonce,
        hostname,
    } = challenge
    else {
        return Err(io::Error::other("expected VVTUN challenge").into());
    };
    if protocol != 2 {
        return Err(io::Error::other("unsupported VVTUN protocol version").into());
    }
    if hostname != runner.hostname {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "deployment audience mismatch",
        )
        .into());
    }
    let nonce = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(nonce.as_str())
        .map_err(|_invalid| io::Error::other("challenge nonce is not base64url"))?;
    if nonce.len() != 32 {
        return Err(io::Error::other("challenge nonce must be 32 bytes").into());
    }
    let nonce: [u8; 32] = nonce
        .try_into()
        .map_err(|_wrong_length| io::Error::other("invalid nonce"))?;
    let signature = runner
        .identity
        .sign_handshake_v2(&nonce, &runner.hostname)?;
    send_control(
        &mut sink,
        &ClientControl::Auth {
            machine_id: runner.identity.machine_id(),
            signature,
        },
    )
    .await?;

    let authed = tokio::time::timeout(runner.handshake_timeout, read_control_frame(&mut reader))
        .await
        .map_err(|_elapsed| io::Error::other("authentication timed out"))??
        .ok_or_else(|| io::Error::other("server closed during authentication"))?;
    let ServerControl::Authed {
        protocol,
        server_version,
        ..
    } = authed
    else {
        return Err(io::Error::other("expected VVTUN authed").into());
    };
    if protocol != 2 {
        return Err(io::Error::other("unsupported VVTUN protocol version").into());
    }
    let server_version = bounded_ascii(&server_version, 64)?;

    let mut capabilities = vec![
        "terminal-v1",
        "session-list-v1",
        "session-metadata-v2",
        "session-create-v1",
        "vivid-bridge-v1",
        "tunnel-attached-v1",
    ];
    if runner.allow_kill {
        capabilities.push("session-kill-v1");
    }
    if mobile.is_some() {
        capabilities.push("mobile-v1");
    }
    send_control(
        &mut sink,
        &ClientControl::MachineStatus {
            vvmux_version: env!("CARGO_PKG_VERSION").to_owned(),
            vvws_protocol: VVWS_VERSION,
            capabilities: capabilities.into_iter().map(str::to_owned).collect(),
        },
    )
    .await?;
    eprintln!(
        "vvmux tunnel connected to {} (server {server_version})",
        runner.url
    );
    if let Some(channel) = &runner.mobile {
        channel.report(&serde_json::json!({"state": "connected", "mobile": mobile.is_some()}));
    }

    // Control loop with the application heartbeat.
    let (leg_reports, mut report_receiver) = mpsc::channel::<ClientControl>(128);
    let mut legs: std::collections::HashMap<u64, tokio::task::JoinHandle<()>> =
        std::collections::HashMap::new();
    let mut seen_leg_ids = HashSet::new();
    let mut heartbeat = tokio::time::interval(runner.heartbeat);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ping_nonce: u64 = 0;
    let mut missed: u32 = 0;
    let mut outcome = (true, None);

    loop {
        tokio::select! {
            incoming = reader.next_frame() => {
                match incoming {
                    Some(Ok(frame)) => {
                        missed = 0;
                        match handle_server_frame(
                            &mut sink,
                            &mut legs,
                            &mut seen_leg_ids,
                            &leg_reports,
                            runner,
                            mobile,
                            frame,
                        ).await {
                            Ok(Some(reconnect_after)) => {
                                outcome = (true, Some(reconnect_after));
                                break;
                            }
                            Ok(None) => {}
                            Err(error) => {
                                eprintln!("vvmux tunnel: {error}");
                                outcome = (true, None);
                                break;
                            }
                        }
                    }
                    Some(Err(error)) => {
                        eprintln!("vvmux tunnel: {error}");
                        outcome = (true, None);
                        break;
                    }
                    None => {
                        outcome = (true, None);
                        break;
                    }
                }
            }
            report = report_receiver.recv() => {
                match report {
                    Some(control) => {
                        if let Err(error) = send_control(&mut sink, &control).await {
                            eprintln!("vvmux tunnel: {error}");
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = heartbeat.tick() => {
                ping_nonce = ping_nonce.wrapping_add(1);
                missed = missed.saturating_add(1);
                if missed > runner.miss_limit {
                    eprintln!("vvmux tunnel: peer missed {missed} heartbeats; declaring it dead");
                    outcome = (true, None);
                    break;
                }
                if let Err(error) = send_control(&mut sink, &ClientControl::Ping { nonce: ping_nonce }).await {
                    eprintln!("vvmux tunnel: {error}");
                    break;
                }
            }
        }
    }

    // Close every leg the server has not closed itself.
    for handle in legs.into_values() {
        handle.abort();
    }
    if let Some(channel) = &runner.mobile {
        channel.report(&serde_json::json!({"state": "disconnected"}));
    }
    Ok(outcome)
}

async fn handle_server_frame<Si: FrameSink>(
    sink: &mut Si,
    legs: &mut std::collections::HashMap<u64, tokio::task::JoinHandle<()>>,
    seen_leg_ids: &mut HashSet<u64>,
    leg_reports: &mpsc::Sender<ClientControl>,
    runner: &TunnelRunner,
    mobile: Option<&Arc<Channel>>,
    frame: Frame,
) -> io::Result<Option<u64>> {
    match frame {
        Frame::Ping(bytes) => {
            sink.send_frame(Frame::Pong(bytes)).await?;
            Ok(None)
        }
        Frame::Pong(_) => Ok(None),
        Frame::Close(_) => Ok(Some(0)),
        Frame::Binary(_) => Err(io::Error::other("binary frame on the VVTUN control tunnel")),
        Frame::Text(text) => match decode_server_control(&text)? {
            ServerControl::Ping { nonce } => {
                send_control(sink, &ClientControl::Pong { nonce }).await?;
                Ok(None)
            }
            ServerControl::Pong { .. } => Ok(None),
            ServerControl::OpenLeg {
                leg_id,
                kind,
                route,
                account,
                ticket,
                subprotocols,
                rate,
            } => {
                let is_mobile = kind == "mobile";
                if rate.is_some() != is_mobile || (is_mobile && mobile.is_none()) {
                    return Err(io::Error::other("mobile leg on a tunnel without them"));
                }
                open_leg(
                    legs,
                    seen_leg_ids,
                    leg_reports,
                    runner,
                    mobile.zip(rate),
                    leg_id,
                    &kind,
                    &route,
                    &account,
                    &ticket,
                    &subprotocols,
                );
                Ok(None)
            }
            ServerControl::SessionRequest {
                request_id,
                operation_id,
                owner,
                account,
                action,
                name,
            } => {
                if !runner.allow_accounts.is_empty() && !runner.allow_accounts.contains(&account) {
                    let _ = leg_reports.try_send(ClientControl::SessionResult {
                        request_id,
                        result: serde_json::json!({"error":"account_rejected"}),
                    });
                } else {
                    runner.metadata.dispatch(
                        request_id,
                        operation_id,
                        owner,
                        account,
                        action,
                        name,
                        runner.state.config_path.clone(),
                        leg_reports.clone(),
                    );
                }
                Ok(None)
            }
            ServerControl::CloseLeg { leg_id, .. } => {
                if let Some(handle) = legs.remove(&leg_id) {
                    handle.abort();
                }
                Ok(None)
            }
            ServerControl::GoingAway {
                reconnect_after_seconds,
                ..
            } => Ok(Some(reconnect_after_seconds)),
            ServerControl::Challenge { .. } | ServerControl::Authed { .. } => {
                Err(io::Error::other("out-of-sequence VVTUN control frame"))
            }
        },
    }
}

fn decode_server_control(text: &str) -> io::Result<ServerControl> {
    if text.len() > CONTROL_MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "VVTUN control frame too large",
        ));
    }
    serde_json::from_str(text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid VVTUN control frame: {error}"),
        )
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "each argument is independent per-tunnel state owned by the control loop"
)]
fn open_leg(
    legs: &mut std::collections::HashMap<u64, tokio::task::JoinHandle<()>>,
    seen_leg_ids: &mut HashSet<u64>,
    leg_reports: &mpsc::Sender<ClientControl>,
    runner: &TunnelRunner,
    mobile: Option<(&Arc<Channel>, u64)>,
    leg_id: u64,
    kind: &str,
    _route: &str,
    account: &str,
    ticket: &str,
    subprotocols: &[String],
) {
    legs.retain(|_, handle| !handle.is_finished());
    if seen_leg_ids.contains(&leg_id) {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "invalid_request".to_owned(),
        });
        return;
    }
    if seen_leg_ids.len() >= MAX_SEEN_LEG_IDS {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "capacity".to_owned(),
        });
        return;
    }
    seen_leg_ids.insert(leg_id);
    if !runner.allow_accounts.is_empty() && !runner.allow_accounts.contains(account) {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "not_permitted".to_owned(),
        });
        return;
    }
    let kind = match kind {
        "vvws" => LegKind::Vvws,
        "vivid" => LegKind::Vivid,
        "mobile"
            if let Some((channel, rate)) = mobile.filter(|(_, rate)| *rate >= mobile::MIN_RATE) =>
        {
            LegKind::Mobile {
                channel: Arc::clone(channel),
                account: account.to_owned(),
                rate,
            }
        }
        _ => {
            let _ = leg_reports.try_send(ClientControl::LegFailed {
                leg_id,
                code: "invalid_request".to_owned(),
            });
            return;
        }
    };
    if legs.len() >= MAX_TUNNEL_LEGS {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "capacity".to_owned(),
        });
        return;
    }
    // The ticket is a one-use 32-byte base64url value; anything else is refused
    // before any network cost.
    let Ok(ticket_bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(ticket) else {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "ticket_rejected".to_owned(),
        });
        return;
    };
    if ticket_bytes.len() != 32 {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "ticket_rejected".to_owned(),
        });
        return;
    }

    let Ok(permit) = Arc::clone(&runner.legs).try_acquire_owned() else {
        let _ = leg_reports.try_send(ClientControl::LegFailed {
            leg_id,
            code: "capacity".to_owned(),
        });
        return;
    };
    let state = runner.state.clone();
    let allow_kill = runner.allow_kill;
    let ticket = ticket.to_owned();
    let subprotocols = subprotocols.to_vec();
    let leg_url = runner.leg_url.clone();
    let reports = leg_reports.clone();
    let handle = tokio::spawn(async move {
        let _permit = permit;
        let result = run_leg(
            &leg_url,
            leg_id,
            kind,
            &ticket,
            &subprotocols,
            &state,
            allow_kill,
        )
        .await;
        if let Err(error) = result {
            let _ = reports.try_send(ClientControl::LegFailed {
                leg_id,
                code: leg_failure_code(&error),
            });
        }
    });
    legs.insert(leg_id, handle);
}

enum LegKind {
    Vvws,
    Vivid,
    Mobile {
        channel: Arc<Channel>,
        account: String,
        rate: u64,
    },
}

async fn run_leg(
    leg_url: &str,
    _leg_id: u64,
    kind: LegKind,
    ticket: &str,
    subprotocols: &[String],
    state: &GatewayState,
    allow_kill: bool,
) -> io::Result<()> {
    let max_bytes = match kind {
        LegKind::Vvws => MAX_FRAME_BYTES,
        LegKind::Vivid => vivid::MAX_SOCKET_CHUNK,
        LegKind::Mobile { .. } => mobile::MAX_MESSAGE_BYTES,
    };
    let offered = ["vvtun.leg.v2".to_owned()];
    let connected = connect_websocket(leg_url, &offered, max_bytes)
        .await
        .map_err(|failure| failure.error)?;
    let mut stream = connected.socket;
    let ticket = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(ticket)
        .map_err(|_invalid| io::Error::other("invalid leg ticket"))?;
    if ticket.len() != 32 {
        return Err(io::Error::other("invalid leg ticket"));
    }
    stream
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            ticket.into(),
        ))
        .await
        .map_err(io::Error::other)?;
    let (sink, reader) = {
        let (sink, stream) = stream.split();
        (TungsteniteSink(sink), TungsteniteStream(stream))
    };
    match kind {
        LegKind::Vvws => {
            super::handle_connection(
                sink,
                reader,
                state.clone(),
                None,
                Some(TunnelContext { allow_kill }),
            )
            .await
        }
        LegKind::Vivid => {
            let (broker, kind) = super::resolve_vivid_leg(subprotocols, state)
                .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))?;
            vivid::serve_socket(sink, reader, broker, kind).await
        }
        LegKind::Mobile {
            channel,
            account,
            rate,
        } => channel.open(&account, rate).serve(sink, reader).await,
    }
}

fn leg_failure_code(error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "ticket_rejected".to_owned(),
        io::ErrorKind::InvalidData => "invalid_subprotocols".to_owned(),
        _ => "transport_error".to_owned(),
    }
}

async fn read_control_frame<St: FrameStream>(reader: &mut St) -> io::Result<Option<ServerControl>> {
    loop {
        let Some(frame) = reader.next_frame().await else {
            return Ok(None);
        };
        let frame = frame?;
        match frame {
            Frame::Text(text) => return decode_server_control(&text).map(Some),
            Frame::Ping(_bytes) => {
                return Err(io::Error::other("server sent a ping before authentication"));
            }
            Frame::Pong(_) => {}
            Frame::Binary(_) => {
                return Err(io::Error::other("binary frame on the VVTUN control tunnel"));
            }
            Frame::Close(_) => return Ok(None),
        }
    }
}

async fn send_control<Si: FrameSink>(sink: &mut Si, control: &ClientControl) -> io::Result<()> {
    let encoded = serde_json::to_vec(control).map_err(io::Error::other)?;
    if encoded.len() > CONTROL_MAX_BYTES {
        return Err(io::Error::other("VVTUN control frame too large to send"));
    }
    sink.send_frame(Frame::Text(String::from_utf8_lossy(&encoded).into_owned()))
        .await
}

/// Connect through validated TLS, or the explicitly permitted loopback development carrier.
async fn connect_websocket(
    url: &str,
    offered: &[String],
    max_bytes: usize,
) -> Result<ConnectedTunnel, TunnelAttemptError> {
    connect_websocket_config(url, offered, max_bytes, None).await
}

async fn connect_websocket_config(
    url: &str,
    offered: &[String],
    max_bytes: usize,
    tls_config: Option<Arc<rustls::ClientConfig>>,
) -> Result<ConnectedTunnel, TunnelAttemptError> {
    let parsed = url::Url::parse(url).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid WebSocket URL: {error}"),
        )
    })?;
    let host = parsed
        .host_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WebSocket URL has no host"))?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "WebSocket URL has no port"))?;
    let tls = match parsed.scheme() {
        "wss" => true,
        "ws" => false,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("WebSocket URL scheme must be wss or ws, got {other}"),
            )
            .into());
        }
    };
    let stream = TcpStream::connect((host.as_str(), port))
        .await
        .map_err(io::Error::other)?;
    let connector = if tls {
        let config = if let Some(config) = tls_config {
            config
        } else {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert).map_err(io::Error::other)?;
            }
            Arc::new(
                rustls::ClientConfig::builder_with_provider(Arc::new(
                    rustls::crypto::aws_lc_rs::default_provider(),
                ))
                .with_safe_default_protocol_versions()
                .map_err(io::Error::other)?
                .with_root_certificates(roots)
                .with_no_client_auth(),
            )
        };
        Some(Connector::Rustls(config))
    } else {
        Some(Connector::Plain)
    };
    let mut config = WebSocketConfig::default();
    config.max_message_size = Some(max_bytes);
    config.max_frame_size = Some(max_bytes);

    let mut request = url.into_client_request().map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid WebSocket URL: {error}"),
        )
    })?;
    if !offered.is_empty() {
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&offered.join(", ")).map_err(io::Error::other)?,
        );
    }
    let (socket, response) = client_async_tls_with_config(request, stream, Some(config), connector)
        .await
        .map_err(|error| match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                let retry_after_seconds = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| parse_retry_after(value, SystemTime::now()));
                TunnelAttemptError {
                    error: io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "WebSocket upgrade was rejected with HTTP {}",
                            response.status()
                        ),
                    ),
                    retry_after_seconds,
                }
            }
            other => io::Error::other(other).into(),
        })?;
    let subprotocol = response
        .headers()
        .get(SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    Ok(ConnectedTunnel {
        socket,
        subprotocol,
    })
}

fn parse_retry_after(value: &HeaderValue, now: SystemTime) -> Option<u64> {
    let value = value.to_str().ok()?.trim();
    let seconds = if let Ok(seconds) = value.parse::<u64>() {
        seconds
    } else {
        let deadline = httpdate::parse_http_date(value).ok()?;
        deadline
            .duration_since(now)
            .unwrap_or(Duration::ZERO)
            .as_secs()
    };
    Some(seconds.min(RECONNECT_MAX.as_secs()))
}

fn bounded_ascii(value: &str, max: usize) -> io::Result<&str> {
    if value.len() > max
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+' | b'/'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "untrusted server string",
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::result_large_err,
        clippy::unnecessary_wraps,
        reason = "the signature is fixed by tungstenite's handshake callback"
    )]
    fn select_test_subprotocol(
        _request: &tokio_tungstenite::tungstenite::handshake::server::Request,
        mut response: tokio_tungstenite::tungstenite::handshake::server::Response,
    ) -> Result<
        tokio_tungstenite::tungstenite::handshake::server::Response,
        tokio_tungstenite::tungstenite::handshake::server::ErrorResponse,
    > {
        response.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(TUNNEL_SUBPROTOCOL),
        );
        Ok(response)
    }

    #[test]
    fn ws_scheme_is_rejected_for_non_loopback_hosts() {
        assert!(split_urls("ws://vvmux.example/t/v2/control").is_err());
        split_urls("wss://vvmux.example/t/v2/control").unwrap();
        split_urls("ws://127.0.0.1:8000/t/v2/control").unwrap();
        split_urls("http://127.0.0.1:8000").unwrap();
    }

    #[test]
    fn https_base_is_canonical_and_urls_are_strict() {
        let endpoints = split_urls("https://vvmux.example:8443").unwrap();
        assert_eq!(
            endpoints.control_url,
            "wss://vvmux.example:8443/t/v2/control"
        );
        assert_eq!(endpoints.leg_url, "wss://vvmux.example:8443/t/v2/leg");
        assert_eq!(endpoints.hostname, "https://vvmux.example:8443");
        assert!(endpoints.requires_content_acknowledgement);

        for bad in [
            "https://user@vvmux.example",
            "https://vvmux.example?route=secret",
            "https://vvmux.example/#fragment",
            "https://vvmux.example/unexpected",
            "wss://vvmux.example/t/v1/leg",
        ] {
            assert!(split_urls(bad).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn retry_after_supports_delta_and_date_and_is_capped() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert_eq!(
            parse_retry_after(&HeaderValue::from_static("17"), now),
            Some(17)
        );
        assert_eq!(
            parse_retry_after(&HeaderValue::from_static("999999"), now),
            Some(RECONNECT_MAX.as_secs())
        );
        let deadline = httpdate::fmt_http_date(now + Duration::from_secs(23));
        assert_eq!(
            parse_retry_after(&HeaderValue::from_str(&deadline).unwrap(), now),
            Some(23)
        );
        assert_eq!(
            parse_retry_after(&HeaderValue::from_static("invalid"), now),
            None
        );
    }

    #[tokio::test]
    async fn v2_connects_with_verified_rustls_roots() {
        let rcgen::CertifiedKey {
            cert,
            signing_key: key_pair,
        } = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
        let certificate = cert.der().clone();
        let private_key = rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der());
        let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], private_key.into())
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping real rustls socket test: {error}");
                return;
            }
            Err(error) => panic!("TLS test listener bind failed: {error}"),
        };
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(tls, select_test_subprotocol)
                .await
                .unwrap();
            let _ = socket.next().await;
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(certificate).unwrap();
        let client_config = Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
        );
        let connected = connect_websocket_config(
            &format!("wss://127.0.0.1:{port}/t/v2/control"),
            &[TUNNEL_SUBPROTOCOL.to_owned()],
            CONTROL_MAX_BYTES,
            Some(client_config),
        )
        .await
        .unwrap();
        drop(connected);
        server.await.unwrap();
    }

    #[test]
    fn full_jitter_stays_within_the_cap() {
        for _ in 0..64 {
            let delay = full_jitter(Duration::from_secs(2));
            assert!(delay <= Duration::from_secs(2));
        }
    }
}
