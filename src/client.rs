// Rust guideline compliant 2026-10-07
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine;
use vivid_gateway::{DeliveryOutcome, MediaChunk, MicrophonePacket};
use vivid_protocol::auth::Secret32;
use zeroize::Zeroizing;

mod file_drops;
#[cfg(unix)]
mod terminal_input;
#[path = "client/window_actions.rs"]
mod window_actions;

#[cfg(test)]
use crate::client_input::parse_configured_action;
use crate::client_input::{
    self, FloatEditScanner, MouseCoordinates, ParsedInput, PrefixParser, Win32InputDecoder,
};
#[cfg(test)]
use crate::ipc::{Action, Axis, Direction, MouseEvent, MouseKind};
use crate::ipc::{ClientMessage, FloatingEditCommand, ServerMessage, SharedWriter};
use crate::layout_file::StartupLayout;
use crate::media_trace::{
    BridgeMediaTraceEvent, MediaKeyframeStage, MediaPlaybackControl, MediaTraceKind,
};
use crate::platform::ClientTerminal;
#[cfg(test)]
use vivid_sdk::presenter::DisplayMetrics;
use vivid_sdk::presenter::{
    BridgeKeyframeRequest, BridgeNode, BridgeSource, BridgeSourceKey, BridgeSourceKind,
    BridgeSurface,
};

/// Typical media chunk size, used to turn the configured byte budget into a chunk count.
const BRIDGE_MEDIA_CHUNK: usize = 128 * 1024;
/// How often the bridge worker reports its counters to the session server.
///
/// Coarse on purpose: these are diagnostics and must not add measurable traffic to the client
/// connection they are measuring.
const METRICS_REPORT_INTERVAL: Duration = Duration::from_secs(2);
/// How often the client checks for host terminal resizes; frequent enough that resizing feels
/// immediate.
#[cfg(windows)]
const DISPLAY_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long a detaching client waits for the server's acknowledgement before leaving anyway.
const DETACH_ACK_TIMEOUT: Duration = Duration::from_secs(2);
/// How often a detaching client checks for the server's acknowledgement.
const DETACH_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// How long the bridge worker sleeps when no queued media can be sent, before checking again.
///
/// A wake signal normally ends the wait early; this bounds the delay if a signal is missed.
const BRIDGE_IDLE_WAIT: Duration = Duration::from_millis(10);
/// How long a client waits for a server it just launched to accept connections.
///
/// The launcher already waited for the readiness report, so this only covers the race between
/// that report and the listener accepting.
const SERVER_START_WAIT: Duration = Duration::from_secs(3);
/// How often a client retries connecting to a server it just launched.
const SERVER_START_POLL: Duration = Duration::from_millis(20);
/// Idle wait for host terminal input when nothing time-sensitive is buffered.
const INPUT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// One 64 MiB graphics transfer plus the largest bounded composed text repaint and framing.
const MAX_ATOMIC_RENDER_BYTES: usize = 128 * 1024 * 1024;

struct PendingRender {
    frame_id: u64,
    session_sequence: u64,
    full: bool,
    bytes: Vec<u8>,
}

enum RenderAssembly {
    Pending,
    Complete(PendingRender),
    Rejected,
}

struct RenderAssembler {
    pending: Option<PendingRender>,
    discarding: Option<u64>,
    maximum_bytes: usize,
}

impl RenderAssembler {
    fn new(maximum_bytes: usize) -> Self {
        Self {
            pending: None,
            discarding: None,
            maximum_bytes,
        }
    }

    fn push(
        &mut self,
        frame_id: u64,
        session_sequence: u64,
        full: bool,
        last: bool,
        bytes: Vec<u8>,
    ) -> RenderAssembly {
        if self.discarding == Some(frame_id) {
            if last {
                self.discarding = None;
            }
            return RenderAssembly::Pending;
        }
        let first_chunk = self.pending.is_none();
        let pending = self.pending.get_or_insert_with(|| PendingRender {
            frame_id,
            session_sequence,
            full,
            bytes: Vec::new(),
        });
        let coherent = pending.frame_id == frame_id
            && pending.session_sequence == session_sequence
            && (first_chunk || !full);
        let fits = pending
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_some_and(|size| size <= self.maximum_bytes);
        if !coherent || !fits {
            self.pending = None;
            self.discarding = (!last).then_some(frame_id);
            return RenderAssembly::Rejected;
        }
        pending.bytes.extend_from_slice(&bytes);
        if last {
            RenderAssembly::Complete(self.pending.take().expect("render is being assembled"))
        } else {
            RenderAssembly::Pending
        }
    }
}

/// How a client joins a session that other clients may already be attached to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JoinOptions {
    /// Detach every other client first.
    pub replace: bool,
    /// Whether to take the session's one media role.
    pub media: crate::ipc::MediaRequest,
    /// Watch without sending input.
    pub read_only: bool,
    /// Draw the tab list here on this terminal only, instead of where the session has it.
    pub tab_view: Option<crate::tab_view::TabView>,
}

/// The outer Vivid capability this client was started with.
///
/// Held in the foreground only, and only so the bridge can be connected again when this client
/// is promoted to presenter after attaching as a viewer.
struct OuterCredentials {
    control: String,
    realtime: Option<String>,
    bulk: Option<String>,
    root_secret: Zeroizing<String>,
}

pub fn attach(
    name: &str,
    join: JoinOptions,
    expect_instance: Option<&str>,
    create: bool,
    target: crate::ipc::AttachmentTarget,
    config_path: Option<&Path>,
) -> io::Result<()> {
    log::info!(
        event = "client.attach.start",
        session = name,
        create = create,
        target:? = target,
        join:? = join;
        "attaching"
    );
    let client_config = crate::config::Config::load(config_path)?;
    let (mut reader, writer) = match crate::server::connect(name) {
        Ok(connection) => {
            log::debug!(
                event = "client.attach.connected",
                session = name;
                "connected to running session"
            );
            connection
        }
        Err(error) if create && is_missing_session(&error) => {
            log::info!(
                event = "client.attach.spawn",
                session = name,
                error:% = error;
                "no live session; starting a server"
            );
            let layout = resolve_startup_layout(config_path, None)?;
            spawn_server(name, config_path, layout.as_ref())?;
            wait_for_server(name)?
        }
        Err(error) => {
            log::error!(
                event = "client.attach.failure",
                session = name,
                error:% = error;
                "cannot connect to session"
            );
            return Err(error);
        }
    };

    crate::automation::check_instance(&mut reader, &writer, expect_instance)?;

    // Keep outer credentials exclusively in the foreground process. Zeroizing guarantees root
    // secret bytes are overwritten when the Vivid bridge or this text-only client closes.
    let outer = match (
        std::env::var("VIVID_ENDPOINT_CONTROL").ok(),
        std::env::var("VIVID_ROOT_SECRET").ok().map(Zeroizing::new),
    ) {
        (Some(control), Some(root_secret)) => Some(OuterCredentials {
            control,
            realtime: std::env::var("VIVID_ENDPOINT_REALTIME").ok(),
            bulk: std::env::var("VIVID_ENDPOINT_BULK").ok(),
            root_secret,
        }),
        _ => None,
    };
    #[cfg(unix)]
    let mut typed = terminal_input::InputBridge::from_env(
        client_config.general.typed_input && !join.read_only,
        outer.as_ref().map(|outer| outer.root_secret.as_str()),
    );
    let vivid = outer.is_some();
    let host_term = std::env::var_os("TERM");
    let host = crate::host_probe::classify(host_term.as_deref(), vivid);
    // Validate the terminal before writing even a candidate probe. The probe's raw-mode guard
    // restores it before IPC admission; the alternate screen still starts only after acceptance.
    let display = crate::platform::current_display_metrics()?;
    let probe = if cfg!(windows) || host == crate::host_probe::Host::Ask {
        crate::platform::probe_kitty_graphics(Instant::now() + crate::host_probe::PROBE_TIMEOUT)?
    } else {
        crate::host_probe::Probe::known(host == crate::host_probe::Host::Known)
    };
    let kitty_graphics = probe.supported;
    let mut typed_ahead = probe.input;
    let mut host_replies = probe.replies;
    log::debug!(
        event = "client.attach.outer",
        vivid = vivid,
        term:? = host_term,
        kitty_graphics = kitty_graphics,
        kitty_host:? = host,
        control_endpoint = std::env::var_os("VIVID_ENDPOINT_CONTROL").is_some();
        "outer terminal capabilities"
    );
    // Negotiate the attachment before entering raw/alternate-screen mode. A rejected attach must
    // remain an ordinary command error: changing terminal state here would visibly clear the
    // caller's Vivido window, and the later terminal teardown would hide the server's diagnostic.
    let presenter_cell_size = Arc::new(AtomicU32::new(pack_cell_size(display)));
    let presenter = request_attachment(
        &mut reader,
        &writer,
        join,
        target.clone(),
        display,
        vivid,
        kitty_graphics,
        outer_identity(vivid, display),
    )?;
    log::info!(event = "client.attach.success", presenter = presenter; "attach accepted by server");
    let terminal = ClientTerminal::enter(kitty_graphics)?;
    #[cfg(unix)]
    if typed.available() {
        send_client(&writer, &ClientMessage::TerminalInputAvailable)?;
    }
    let input_route = Arc::new(AtomicU64::new(0));
    let reported_input_route = Arc::clone(&input_route);
    #[cfg(unix)]
    let (input_admissions, admitted_input) = mpsc::sync_channel(8);

    let stopped = Arc::new(AtomicBool::new(false));
    let ipc_cancel = reader.cancel_handle();
    let read_stopped = Arc::clone(&stopped);
    let read_writer = Arc::clone(&writer);
    // Authoritative float-edit mode state travels from the reader thread to the input loop
    // through this bounded channel; edit keys are parsed only while a confirmed mode is active.
    let (mode_sender, mode_receiver) = mpsc::sync_channel::<(u64, bool)>(8);
    // A ConPTY read can wait for a character through many overlay focus
    // changes. Never park the IPC reader (including media) behind that read.
    let input_mode = Arc::new(Mutex::new(client_input::PendingInputMode::default()));
    let reported_mode = Arc::clone(&input_mode);
    let (plugin_keymap_sender, plugin_keymap_receiver) = mpsc::sync_channel(8);
    let output = terminal.output()?;
    let output = Arc::new(Mutex::new(output));
    let mut output_thread = TerminalOutput::spawn(output, Arc::clone(&writer))?;
    if !(vivid && presenter) {
        write_media_role_title(
            &output_thread,
            vivid && join.media != crate::ipc::MediaRequest::Never,
            presenter,
        );
    }
    let bridge_display = display;
    let bridge_cell_size = Arc::clone(&presenter_cell_size);
    let bridge_queue_records =
        (client_config.media.ipc_queue_bytes / BRIDGE_MEDIA_CHUNK).clamp(1, 1024);
    let reader_thread = thread::Builder::new()
        .name("vvmux-render".into())
        .spawn(move || {
            // Connected only while this client presents media. A viewer holds no outer bridge,
            // so a second attachment costs its outer presenter nothing.
            let connect_bridge = |display: vivid_sdk::presenter::DisplayMetrics| {
                let outer = outer.as_ref()?;
                let bridge = Secret32::from_hex(&outer.root_secret)
                    .map_err(|error| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("VIVID_ROOT_SECRET is invalid: {error}"),
                        )
                    })
                    .and_then(|secret| {
                        let mut builder = vivid_gateway::OuterBridge::builder(secret, display)
                            .control_endpoint(outer.control.clone())
                            .external_overlay_document_editing()
                            .external_file_drops();
                        if let Some(endpoint) = &outer.realtime {
                            builder = builder.realtime_endpoint(endpoint.clone());
                        }
                        if let Some(endpoint) = &outer.bulk {
                            builder = builder.bulk_endpoint(endpoint.clone());
                        }
                        builder.build()
                    });
                match bridge {
                    Ok(bridge) => {
                        let presenter_display = bridge.display_metrics();
                        bridge_cell_size
                            .store(pack_cell_size(presenter_display), Ordering::Release);
                        if presenter_display != display {
                            let _ = send_client(
                                &read_writer,
                                &ClientMessage::Resize(presenter_display),
                            );
                        }
                        match BridgeWorker::spawn(
                            bridge,
                            Arc::clone(&read_writer),
                            bridge_queue_records,
                            Arc::clone(&bridge_cell_size),
                        ) {
                            Ok(worker) => Some(worker),
                            Err(error) => {
                                log::warn!(
                                    event = "client.bridge.start.failure",
                                    error:% = error;
                                    "bridge worker failed to start; media disabled"
                                );
                                write_title(
                                    &output_thread,
                                    &format!("vvmux media disabled: {error}"),
                                );
                                None
                            }
                        }
                    }
                    Err(error) => {
                        log::warn!(
                            event = "client.bridge.connect.failure",
                            error:% = error;
                            "outer bridge connect failed; media disabled"
                        );
                        write_title(&output_thread, &format!("vvmux media disabled: {error}"));
                        None
                    }
                }
            };
            let mut bridge = if vivid && join.media != crate::ipc::MediaRequest::Never {
                connect_bridge(bridge_display)
            } else {
                None
            };
            let mut media_retry_at: Option<Instant> = None;
            let mut render_assembler = RenderAssembler::new(MAX_ATOMIC_RENDER_BYTES);
            while let Ok(message) = reader.recv_server() {
                if bridge.as_ref().is_some_and(BridgeWorker::gave_up) {
                    if let Some(worker) = bridge.take() {
                        worker.abandon();
                    }
                    write_title(
                        &output_thread,
                        "vvmux media disabled: the outer media endpoints refuse connections",
                    );
                    media_retry_at = Some(Instant::now() + OUTER_MEDIA_RETRY);
                    wake_after(&read_writer, OUTER_MEDIA_RETRY);
                }
                // The side channels of a forwarded session are restarted by the SSH wrapper while
                // the session lasts, so look again rather than stay without media until reattach.
                if bridge.is_none() && media_retry_at.is_some_and(|at| Instant::now() >= at) {
                    let mut display =
                        crate::platform::current_display_metrics().unwrap_or(bridge_display);
                    apply_cell_size(&mut display, bridge_cell_size.load(Ordering::Acquire));
                    bridge = connect_bridge(display);
                    log::info!(
                        event = "client.bridge.retry",
                        connected = bridge.is_some();
                        "outer media retry"
                    );
                    media_retry_at = if bridge.is_some() {
                        // Ask for the projection again: the session sent it to a client whose
                        // bridge was gone.
                        let _ = send_client(
                            &read_writer,
                            &ClientMessage::BridgeSnapshotRetry {
                                reset_outer_session: true,
                            },
                        );
                        None
                    } else {
                        wake_after(&read_writer, OUTER_MEDIA_RETRY);
                        Some(Instant::now() + OUTER_MEDIA_RETRY)
                    };
                }
                match message {
                    ServerMessage::TerminalInputRoute(route) => {
                        reported_input_route.store(route.unwrap_or_default(), Ordering::Release);
                    }
                    ServerMessage::TerminalInputAdmission {
                        route,
                        sequence,
                        accepted,
                    } => {
                        #[cfg(unix)]
                        let _ = input_admissions.try_send((route, sequence, accepted));
                        #[cfg(not(unix))]
                        let _ = (route, sequence, accepted);
                    }
                    ServerMessage::Render {
                        frame_id,
                        session_sequence,
                        full,
                        last,
                        bytes,
                    } => {
                        let completed = match render_assembler.push(
                            frame_id,
                            session_sequence,
                            full,
                            last,
                            bytes,
                        ) {
                            RenderAssembly::Pending => continue,
                            RenderAssembly::Rejected => {
                                let _ = send_client(&read_writer, &ClientMessage::RenderResync);
                                continue;
                            }
                            RenderAssembly::Complete(completed) => completed,
                        };
                        // Queue the complete upload-and-repaint unit. The acknowledgement is sent
                        // only after all bytes reach the terminal.
                        if !output_thread.enqueue_frame(
                            completed.frame_id,
                            completed.full,
                            true,
                            completed.bytes,
                        ) {
                            // The backlog was discarded, so the screen no longer matches what the
                            // server believes it drew. Only a full redraw can restore agreement.
                            let _ = send_client(&read_writer, &ClientMessage::RenderResync);
                        }
                    }
                    ServerMessage::Title(title) => {
                        write_title(&output_thread, &title);
                    }
                    ServerMessage::Bell => {
                        output_thread.enqueue_control(b"\x07".to_vec());
                    }
                    ServerMessage::Notify { title, body, .. } => {
                        if let Some(sequence) =
                            crate::notify::notification_sequence(&title, body.as_deref())
                        {
                            output_thread.enqueue_control(sequence);
                        }
                        // Independent of the escape: a terminal vvmux cannot notify through can
                        // still make a sound.
                        crate::notify::play_sound(&client_config.notifications.sound_command);
                    }
                    ServerMessage::Clipboard(text) => {
                        output_thread.enqueue_control(clipboard_control_sequence(&text));
                    }
                    ServerMessage::Status(status) => {
                        write_title(&output_thread, &format!("vvmux: {status}"));
                    }
                    ServerMessage::PluginKeymap { bindings, .. } => {
                        let _ = plugin_keymap_sender.send(bindings);
                    }
                    ServerMessage::MediaSnapshot {
                        overlay_input_epochs,
                        microphones,
                        revision,
                        surfaces,
                        tracks,
                        nodes,
                        videos_needing_keyframes,
                    } => {
                        if let Some(bridge) = &mut bridge {
                            bridge.replace_snapshot(BridgeSnapshot {
                                overlay_input_epochs,
                                microphones,
                                generation: 0,
                                virtual_revision: revision,
                                surfaces,
                                tracks,
                                nodes,
                                videos_needing_keyframes,
                            });
                        }
                    }
                    ServerMessage::FileDrop {
                        bridge_instance_id,
                        message,
                    } => {
                        if let Some(worker) = bridge.as_mut() {
                            worker.queue_file_drop(bridge_instance_id, message);
                        }
                    }
                    ServerMessage::OverlayHostRequest {
                        bridge_instance_id,
                        request,
                    } => {
                        if let Some(bridge) = &mut bridge {
                            bridge.queue_overlay_request(bridge_instance_id, request);
                        }
                    }
                    ServerMessage::WindowActionRequest(request) => {
                        if let Some(bridge) = &mut bridge {
                            bridge.queue_window_action(request);
                        }
                    }
                    ServerMessage::WindowActionDecision {
                        bridge_instance_id,
                        id,
                        allowed,
                        remaining_us,
                    } => {
                        if let Some(bridge) = &mut bridge {
                            bridge.queue_window_action_decision(
                                bridge_instance_id,
                                id,
                                allowed,
                                remaining_us,
                            );
                        }
                    }
                    ServerMessage::WindowActionRetired {
                        bridge_instance_id,
                        id,
                    } => {
                        if let Some(bridge) = &mut bridge {
                            bridge.retire_window_action(bridge_instance_id, id);
                        }
                    }
                    ServerMessage::MediaRecord {
                        presentation,
                        delivery_id,
                        source,
                        record_type,
                        offset,
                        total,
                        last,
                        bytes,
                    } => {
                        if let Some(bridge) = &mut bridge {
                            bridge.queue_media(BridgeMedia {
                                presentation,
                                generation: 0,
                                delivery_id,
                                source,
                                record_type,
                                offset,
                                total,
                                last,
                                bytes,
                            });
                        }
                    }
                    ServerMessage::FloatingEditMode { mode_id, pane, .. } => {
                        // Preserve every actor-authoritative transition. The input loop polls at
                        // most 100 ms, so this bounded send cannot turn into unbounded reader
                        // backpressure, while `try_send` could silently strand the client in a
                        // stale edit mode.
                        let _ = mode_sender.send((mode_id, pane.is_some()));
                    }
                    ServerMessage::InputMode {
                        keyboard_flags,
                        sgr_pixels,
                    } => {
                        // Apply the mode to the host before accepting its new encoding. The input
                        // parser understands Kitty reports as vvmux prefix chords while passing
                        // every non-command report through byte-for-byte to the pane.
                        // Kitty and Ghostty share one mouse encoding across 1006 and 1016:
                        // resetting 1016 selects legacy X10, even if 1006 was enabled earlier.
                        // Restore SGR after the reset so coordinate bytes never become pane input.
                        let mouse_mode = if sgr_pixels {
                            "\x1b[?1016h"
                        } else {
                            "\x1b[?1016l\x1b[?1006h"
                        };
                        output_thread.enqueue_control(
                            format!("\x1b[={keyboard_flags}u{mouse_mode}").into_bytes(),
                        );
                        let coordinates = if sgr_pixels {
                            MouseCoordinates::Pixels
                        } else {
                            MouseCoordinates::Cells
                        };
                        reported_mode
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .update(keyboard_flags, coordinates);
                    }
                    ServerMessage::MediaRole { presenter } => {
                        // The following projection removes or adds exclusive tracks. Keep the
                        // existing bridge and retained content through the role change.
                        if presenter && bridge.is_none() {
                            let mut display = crate::platform::current_display_metrics()
                                .unwrap_or(bridge_display);
                            apply_cell_size(&mut display, bridge_cell_size.load(Ordering::Acquire));
                            bridge = connect_bridge(display);
                        }
                        if !presenter {
                            media_retry_at = None;
                        }
                        write_media_role_title(&output_thread, vivid, presenter);
                    }
                    ServerMessage::Pong => {}
                    ServerMessage::Attached { .. }
                    | ServerMessage::Detached { .. }
                    | ServerMessage::Error(_)
                    | ServerMessage::Automation(_)
                    | ServerMessage::AutomationChunk { .. }
                    | ServerMessage::PluginEvent { .. }
                    | ServerMessage::SubscriptionEnded { .. } => break,
                }
            }
            output_thread.stop();
            read_stopped.store(true, Ordering::Release);
        })?;

    #[cfg(windows)]
    let resize_stopped = Arc::clone(&stopped);
    #[cfg(windows)]
    let resize_writer = Arc::clone(&writer);
    #[cfg(windows)]
    let resize_cell_size = presenter_cell_size;
    #[cfg(windows)]
    let resize_thread = match thread::Builder::new()
        .name("vvmux-display".into())
        .spawn(move || {
            let mut last_display = display;
            while !resize_stopped.load(Ordering::Acquire) {
                thread::sleep(DISPLAY_POLL_INTERVAL);
                if resize_stopped.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut current) = crate::platform::current_display_metrics() else {
                    continue;
                };
                apply_cell_size(&mut current, resize_cell_size.load(Ordering::Acquire));
                if current != last_display {
                    if send_client(&resize_writer, &ClientMessage::Resize(current)).is_err() {
                        resize_stopped.store(true, Ordering::Release);
                        break;
                    }
                    last_display = current;
                }
            }
        }) {
        Ok(thread) => thread,
        Err(error) => {
            ipc_cancel.cancel();
            let _ = reader_thread.join();
            return Err(error);
        }
    };

    #[cfg(unix)]
    let signal_stopped = Arc::clone(&stopped);
    #[cfg(unix)]
    let mut signals =
        match signal_hook::iterator::Signals::new([libc::SIGINT, libc::SIGTERM, libc::SIGHUP]) {
            Ok(signals) => signals,
            Err(error) => {
                ipc_cancel.cancel();
                let _ = reader_thread.join();
                return Err(error);
            }
        };
    #[cfg(unix)]
    let signal_handle = signals.handle();
    #[cfg(unix)]
    let signal_thread = match thread::Builder::new()
        .name("vvmux-client-signals".into())
        .spawn(move || {
            if signals.forever().next().is_some() {
                signal_stopped.store(true, Ordering::Release);
            }
        }) {
        Ok(thread) => thread,
        Err(error) => {
            signal_handle.close();
            ipc_cancel.cancel();
            let _ = reader_thread.join();
            return Err(error);
        }
    };

    let mut workers = ClientWorkers {
        stopped: Arc::clone(&stopped),
        ipc_cancel,
        reader_thread: Some(reader_thread),
        #[cfg(windows)]
        resize_thread: Some(resize_thread),
        #[cfg(unix)]
        signal_handle,
        #[cfg(unix)]
        signal_thread: Some(signal_thread),
    };

    let direct = !matches!(target, crate::ipc::AttachmentTarget::Session);
    let mut parser = PrefixParser::new_with_mode(
        crate::config::parse_control_chord(&client_config.general.prefix).unwrap_or(0x02),
        &client_config.keys.prefix,
        direct,
    );
    parser.set_conpty_input_transport(
        std::env::var("VIVID_ANCHOR_TRANSPORT").is_ok_and(|transport| transport == "conpty"),
    );
    #[cfg(not(windows))]
    let mut last_display = display;
    let mut float_mode: Option<u64> = None;
    let mut float_scanner = FloatEditScanner::default();
    let mut win32_input = Win32InputDecoder::default();
    let mut detach_requested_at: Option<Instant> = None;
    let result = (|| -> io::Result<()> {
        while !stopped.load(Ordering::Acquire) {
            if let Some(requested_at) = detach_requested_at {
                if requested_at.elapsed() >= DETACH_ACK_TIMEOUT {
                    break;
                }
                thread::sleep(DETACH_POLL_INTERVAL);
                continue;
            }
            while let Ok((mode_id, active)) = mode_receiver.try_recv() {
                if active {
                    float_mode = Some(mode_id);
                    float_scanner.reset();
                } else if float_mode == Some(mode_id) {
                    float_mode = None;
                    let residue = float_scanner.reset();
                    if !residue.is_empty() {
                        send_client(&writer, &ClientMessage::Input(residue))?;
                    }
                }
            }
            input_mode
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .apply(&mut parser);
            while let Ok(bindings) = plugin_keymap_receiver.try_recv() {
                parser.set_plugin_bindings(bindings);
            }
            #[cfg(unix)]
            if typed.poll(
                input_route.load(Ordering::Acquire),
                &mut parser,
                &writer,
                &admitted_input,
            )? {
                detach_requested_at = Some(Instant::now());
                continue;
            }
            let mut bytes = [0_u8; 4096];
            // A held bare Escape has to reach the pane on its own timescale, not on the idle poll
            // interval, or a modal editor appears to swallow the first press.
            let poll = if parser.holds_bare_escape()
                || float_scanner.holds_bare_escape()
                || host_replies.holds_escape()
            {
                client_input::ESCAPE_DELAY
            } else {
                INPUT_POLL_INTERVAL
            };
            #[cfg(unix)]
            let poll = if typed.needs_poll() {
                poll.min(Duration::from_millis(8))
            } else {
                poll
            };
            let initial_input = !typed_ahead.is_empty();
            let read = if initial_input {
                Some(typed_ahead.len())
            } else {
                terminal.read_input(&mut bytes, poll)?
            };
            let input = if let Some(read) = read {
                if read == 0 {
                    let _ = send_client(&writer, &ClientMessage::Detach);
                    detach_requested_at = Some(Instant::now());
                    continue;
                }
                Some(if initial_input {
                    std::mem::take(&mut typed_ahead)
                } else {
                    host_replies.feed(&bytes[..read])
                })
            } else {
                let expired = host_replies.expire(Instant::now());
                (!expired.is_empty()).then_some(expired)
            };
            if let Some(input) = input {
                // The host may have switched encodings during read_input.
                input_mode
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .apply(&mut parser);
                let input = win32_input.decode(&input);
                let parsed = if let Some(mode_id) = float_mode {
                    // Scan edit keys before the ordinary prefix/mouse parser. In particular, that
                    // parser buffers ESC while deciding whether it begins SGR mouse input, which
                    // would otherwise make a bare Escape unable to cancel the modal edit.
                    let (commands, forward) = float_scanner.scan(&input);
                    for command in commands {
                        send_client(&writer, &ClientMessage::FloatingEdit { mode_id, command })?;
                        if matches!(
                            command,
                            FloatingEditCommand::Commit | FloatingEditCommand::Cancel
                        ) {
                            float_mode = None;
                        }
                    }
                    parser.feed(&forward)
                } else {
                    parser.feed(&input)
                };
                for command in parsed {
                    match command {
                        ParsedInput::Input(bytes) => {
                            send_client(&writer, &crate::client_input::key_input_message(bytes))?;
                        }
                        ParsedInput::Action(action) => {
                            send_client(&writer, &ClientMessage::Action(action))?;
                        }
                        ParsedInput::Mouse(mouse, coordinates) => {
                            let message = match coordinates {
                                MouseCoordinates::Cells => ClientMessage::Mouse(mouse),
                                MouseCoordinates::Pixels => ClientMessage::PixelMouse(mouse),
                            };
                            send_client(&writer, &message)?;
                        }
                        ParsedInput::Focus(focused) => {
                            send_client(&writer, &ClientMessage::Focus(focused))?;
                        }
                        ParsedInput::ClaimMedia => {
                            send_client(&writer, &ClientMessage::ClaimMedia)?;
                        }
                        ParsedInput::Detach => {
                            send_client(&writer, &ClientMessage::Detach)?;
                            // Keep the reader alive until the session actor acknowledges Detach.
                            // Closing IPC immediately can let a new attach overtake the old detach,
                            // producing an empty alternate screen and then tearing down its newly
                            // opened Vivid connection with a Windows socket reset.
                            detach_requested_at = Some(Instant::now());
                            break;
                        }
                    }
                }
            } else {
                let now = Instant::now();
                if let Some(mode_id) = float_mode
                    && let Some(command) = float_scanner.expire(now)
                {
                    send_client(&writer, &ClientMessage::FloatingEdit { mode_id, command })?;
                    float_mode = None;
                }
                if let Some(escape) = parser.expire(now) {
                    send_client(&writer, &ClientMessage::Input(escape))?;
                }
            }
            #[cfg(not(windows))]
            {
                if let Ok(mut display) = terminal.display_metrics() {
                    // The TTY remains authoritative for its live grid, but its pixel metrics are
                    // not the geometry the outer Vivid presenter actually renders. In particular,
                    // Linux TIOCGWINSZ values can differ from Vivido's WELCOME metrics. Publishing
                    // those values makes nested raster producers size their source differently
                    // from the projected node and forces the outer renderer to resample it.
                    apply_cell_size(&mut display, presenter_cell_size.load(Ordering::Acquire));
                    if display != last_display {
                        send_client(&writer, &ClientMessage::Resize(display))?;
                        last_display = display;
                    }
                }
            }
        }
        Ok(())
    })();
    workers.stop();
    drop(terminal);
    result
}

/// What this client can say about the Vivido window presenting it, with nothing sensitive in it.
///
/// Read here and nowhere else: the environment this reads is the foreground client's, and it is
/// deliberately scrubbed from every pane. `VIVID_*` never appears in the result — not the
/// endpoint, not the root secret, not a derived value — because the whole reason this struct
/// exists is to give the daemon an identity without giving it authority.
fn outer_identity(
    vivid: bool,
    display: vivid_sdk::presenter::DisplayMetrics,
) -> Option<crate::ipc::OuterIdentity> {
    let window_id = std::env::var("VIVIDO_WINDOW_ID")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok());
    let session = std::env::var("VIVIDO_SESSION")
        .ok()
        .filter(|value| !value.is_empty());
    // Set by `vvssh` in the remote shell, so a pane here is on a different machine from the
    // Vivido window presenting it and cannot reach its automation socket.
    let remote = std::env::var_os("VIVID_REMOTE").is_some_and(|value| value == "1");
    // Nothing to say. A client with no window ID, no session name, and no Vivid endpoint is not
    // hosted by a Vivido window in any way a pane agent could act on.
    if window_id.is_none() && session.is_none() && !vivid {
        return None;
    }
    Some(crate::ipc::OuterIdentity {
        vivido_window_id: window_id,
        vivido_session: session,
        has_outer_endpoint: vivid,
        remote,
        cell_width: display.cell_width,
        cell_height: display.cell_height,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads the client loop's independently owned state"
)]
fn request_attachment(
    reader: &mut crate::ipc::RecordReader,
    writer: &SharedWriter,
    join: JoinOptions,
    target: crate::ipc::AttachmentTarget,
    display: vivid_sdk::presenter::DisplayMetrics,
    vivid: bool,
    kitty_graphics: bool,
    outer: Option<crate::ipc::OuterIdentity>,
) -> io::Result<bool> {
    send_client(
        writer,
        &ClientMessage::Attach {
            replace: join.replace,
            target,
            display,
            vivid,
            kitty_graphics,
            outer,
            media: join.media,
            read_only: join.read_only,
            tab_view: join.tab_view,
        },
    )?;
    match reader.recv_server()? {
        ServerMessage::Attached { presenter, .. } => Ok(presenter),
        ServerMessage::Error(message) => {
            log::error!(
                event = "client.attach.rejected",
                reason = message.as_str();
                "attach rejected by server"
            );
            Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session returned an unexpected attachment reply",
        )),
    }
}

struct ClientWorkers {
    stopped: Arc<AtomicBool>,
    ipc_cancel: crate::platform::ConnectionCancel,
    reader_thread: Option<thread::JoinHandle<()>>,
    #[cfg(windows)]
    resize_thread: Option<thread::JoinHandle<()>>,
    #[cfg(unix)]
    signal_handle: signal_hook::iterator::Handle,
    #[cfg(unix)]
    signal_thread: Option<thread::JoinHandle<()>>,
}

impl ClientWorkers {
    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.ipc_cancel.cancel();
        if let Some(thread) = self.reader_thread.take() {
            let _ = thread.join();
        }
        #[cfg(windows)]
        if let Some(thread) = self.resize_thread.take() {
            let _ = thread.join();
        }
        #[cfg(unix)]
        {
            self.signal_handle.close();
            if let Some(thread) = self.signal_thread.take() {
                let _ = thread.join();
            }
        }
    }
}

impl Drop for ClientWorkers {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) struct BridgeSnapshot {
    pub(crate) overlay_input_epochs: Vec<(vivid_sdk::presenter::BridgeSurfaceKey, u64)>,
    pub(crate) microphones: Vec<vivid_sdk::presenter::MicrophoneRequest>,
    pub(crate) generation: u64,
    pub(crate) virtual_revision: u64,
    pub(crate) surfaces: Vec<BridgeSurface>,
    pub(crate) tracks: Vec<BridgeSource>,
    pub(crate) nodes: Vec<BridgeNode>,
    pub(crate) videos_needing_keyframes: Vec<BridgeSourceKey>,
}

pub(crate) struct BridgeMedia {
    pub(crate) generation: u64,
    pub(crate) delivery_id: u64,
    pub(crate) presentation: u64,
    pub(crate) source: BridgeSourceKey,
    pub(crate) record_type: u16,
    pub(crate) offset: u32,
    pub(crate) total: u32,
    pub(crate) last: bool,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct BridgeClientSender(
    Arc<dyn Fn(ClientMessage) -> io::Result<()> + Send + Sync + 'static>,
    Arc<dyn Fn() + Send + Sync>,
);

impl BridgeClientSender {
    pub(crate) fn new(
        send: impl Fn(ClientMessage) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(send), Arc::new(|| {}))
    }

    pub(crate) fn with_cancel(mut self, cancel: impl Fn() + Send + Sync + 'static) -> Self {
        self.1 = Arc::new(cancel);
        self
    }

    fn send(&self, message: ClientMessage) -> io::Result<()> {
        (self.0)(message)
    }
}

/// Media bytes queued for the outer bridge; past this, new deliveries are refused until the queue
/// drains.
const BRIDGE_QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// Most media sources with queued deliveries at once.
const BRIDGE_QUEUE_SOURCES: usize = 1024;
/// Most media chunks queued for the outer bridge.
const BRIDGE_QUEUE_CHUNKS: usize = 4096;
/// Most dropped delivery IDs remembered, so their late chunks are recognized and discarded.
const BRIDGE_DROPPED_IDS: usize = 4096;
// Match the SDK original-copy bound, including outcomes not yet consumed.
const BRIDGE_PRESENTATIONS: usize = 64;

pub(crate) struct BridgeWorker {
    admitted_sources: HashSet<BridgeSourceKey>,
    /// Ends the outer bridge and the client's session connection together: a failed bridge is
    /// fatal to its client.
    cancel: Arc<dyn Fn() + Send + Sync>,
    /// Ends the outer bridge alone, for a client that stays attached after losing the media role.
    release_bridge: Arc<dyn Fn() + Send + Sync>,
    media: Arc<Mutex<TrackMediaQueues>>,
    media_wakeup: Option<mpsc::SyncSender<()>>,
    queue_records_per_track: usize,
    snapshot: Arc<Mutex<Option<BridgeSnapshot>>>,
    dropped: Arc<Mutex<HashSet<u64>>>,
    generation: u64,
    /// Incremented by the reader thread when a media record cannot be queued; folded into the
    /// worker's periodic report so a drop storm is visible in `inspect-media`.
    queue_drops: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[derive(Default)]
struct TrackMediaQueues {
    file_drops: VecDeque<(u64, crate::ipc::FileDropOutput)>,
    file_drop_overflow: Option<u64>,
    window_actions: window_actions::Queue,
    dropped_presentations: HashMap<u64, BridgeSourceKey>,
    host_requests: VecDeque<(u64, vivid_sdk::presenter::OverlayHostRequest)>,
    bytes: usize,
    chunks: usize,
    tracks: HashMap<BridgeSourceKey, VecDeque<BridgeMedia>>,
    ready: VecDeque<BridgeSourceKey>,
    ready_set: HashSet<BridgeSourceKey>,
}

impl TrackMediaQueues {
    fn push(&mut self, media: BridgeMedia, capacity: usize) -> Result<(), BridgeMedia> {
        let key = media.source;
        if capacity == 0
            || self.chunks >= BRIDGE_QUEUE_CHUNKS
            || media.bytes.capacity() > BRIDGE_QUEUE_BYTES.saturating_sub(self.bytes)
            || (!self.tracks.contains_key(&key) && self.tracks.len() >= BRIDGE_QUEUE_SOURCES)
        {
            return Err(media);
        }
        let queue = self.tracks.entry(key).or_default();
        if queue.len() >= capacity {
            return Err(media);
        }
        self.bytes += media.bytes.capacity();
        self.chunks += 1;
        queue.push_back(media);
        if self.ready_set.insert(key) {
            self.ready.push_back(key);
        }
        Ok(())
    }

    #[cfg(test)]
    fn pop(&mut self) -> Option<BridgeMedia> {
        self.pop_where(|_| true)
    }

    fn pop_where(
        &mut self,
        mut accepts: impl FnMut(BridgeSourceKey) -> bool,
    ) -> Option<BridgeMedia> {
        self.pop_media_where(|media| accepts(media.source))
    }

    fn retry_front(&mut self, media: BridgeMedia, capacity: usize) -> Result<(), BridgeMedia> {
        let key = media.source;
        self.push(media, capacity)?;
        let queue = self.tracks.get_mut(&key).expect("requeued source");
        let media = queue.pop_back().expect("requeued chunk");
        queue.push_front(media);
        Ok(())
    }

    fn pop_media_where(
        &mut self,
        mut accepts: impl FnMut(&BridgeMedia) -> bool,
    ) -> Option<BridgeMedia> {
        let ready = self.ready.len();
        for _ in 0..ready {
            let key = self.ready.pop_front()?;
            if self
                .tracks
                .get(&key)
                .and_then(|q| q.front())
                .is_some_and(|media| !accepts(media))
            {
                self.ready.push_back(key);
                continue;
            }
            self.ready_set.remove(&key);
            let Some(queue) = self.tracks.get_mut(&key) else {
                continue;
            };
            let media = queue.pop_front();
            if let Some(media) = &media {
                self.bytes -= media.bytes.capacity();
                self.chunks -= 1;
            }
            if queue.is_empty() {
                self.tracks.remove(&key);
            } else {
                self.ready.push_back(key);
                self.ready_set.insert(key);
            }
            return media;
        }
        None
    }

    fn source_keys(&self) -> HashSet<BridgeSourceKey> {
        self.tracks.keys().copied().collect()
    }
}

impl BridgeWorker {
    pub(crate) fn queue_overlay_request(
        &mut self,
        bridge_instance_id: u64,
        request: vivid_sdk::presenter::OverlayHostRequest,
    ) {
        let mut queues = self.media.lock().unwrap();
        if queues.host_requests.len() >= 64 {
            (self.cancel)();
            return;
        }
        queues
            .host_requests
            .push_back((bridge_instance_id, request));
        if let Some(wakeup) = &self.media_wakeup {
            let _ = wakeup.try_send(());
        }
    }
    fn spawn(
        bridge: vivid_gateway::OuterBridge,
        client_writer: SharedWriter,
        queue_records: usize,
        presenter_cell_size: Arc<AtomicU32>,
    ) -> io::Result<Self> {
        let cancel = client_writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancel_handle();
        Self::spawn_inner(
            bridge,
            BridgeClientSender::new(move |message| send_client(&client_writer, &message))
                .with_cancel(move || cancel.cancel()),
            queue_records,
            Some(presenter_cell_size),
        )
    }

    #[cfg(any(test, feature = "server-capability"))]
    pub(crate) fn spawn_with_sender(
        bridge: vivid_gateway::OuterBridge,
        client_writer: BridgeClientSender,
        queue_records: usize,
    ) -> io::Result<Self> {
        Self::spawn_inner(bridge, client_writer, queue_records, None)
    }

    fn spawn_inner(
        mut bridge: vivid_gateway::OuterBridge,
        client_writer: BridgeClientSender,
        queue_records: usize,
        presenter_cell_size: Option<Arc<AtomicU32>>,
    ) -> io::Result<Self> {
        bridge.set_external_overlay_input_epochs(&[])?;
        let bridge_cancel = bridge.cancel_handle();
        let client_cancel = Arc::clone(&client_writer.1);
        let release_cancel = bridge_cancel.clone();
        let release_bridge: Arc<dyn Fn() + Send + Sync> = Arc::new(move || release_cancel.cancel());
        let cancel: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            client_cancel();
            bridge_cancel.cancel();
        });
        let bridge_instance_id = new_bridge_instance_id()?;
        let media = Arc::new(Mutex::new(TrackMediaQueues::default()));
        let (media_wakeup, receiver) = mpsc::sync_channel(1);
        let snapshot = Arc::new(Mutex::new(None));
        let dropped = Arc::new(Mutex::new(HashSet::new()));
        let queue_drops = Arc::new(AtomicU64::new(0));
        let worker_snapshot = Arc::clone(&snapshot);
        let worker_dropped = Arc::clone(&dropped);
        let worker_drops = Arc::clone(&queue_drops);
        let worker_media = Arc::clone(&media);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let thread = thread::Builder::new()
            .name("vvmux-media-bridge".into())
            .spawn(move || {
                run_bridge_worker(
                    bridge,
                    client_writer,
                    receiver,
                    worker_media,
                    worker_snapshot,
                    worker_dropped,
                    worker_drops,
                    worker_stopped,
                    bridge_instance_id,
                    presenter_cell_size,
                    queue_records,
                );
            })?;
        Ok(Self {
            admitted_sources: HashSet::new(),
            cancel,
            release_bridge,
            media,
            media_wakeup: Some(media_wakeup),
            queue_records_per_track: queue_records,
            snapshot,
            dropped,
            generation: 0,
            queue_drops,
            stopped,
            thread: Some(thread),
        })
    }

    pub(crate) fn replace_snapshot(&mut self, mut snapshot: BridgeSnapshot) {
        let Some(generation) = self.generation.checked_add(1) else {
            self.stopped.store(true, Ordering::Release);
            (self.cancel)();
            return;
        };
        if snapshot.tracks.len() > BRIDGE_QUEUE_SOURCES {
            self.stopped.store(true, Ordering::Release);
            (self.cancel)();
            return;
        }
        self.generation = generation;
        self.admitted_sources = snapshot.tracks.iter().map(|track| track.key).collect();
        let mut retired = Vec::new();
        {
            let mut queues = self
                .media
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while let Some(media) = queues.pop_where(|key| !self.admitted_sources.contains(&key)) {
                retired.push(media);
            }
        }
        for media in retired {
            self.mark_dropped(media.delivery_id);
            self.mark_presentation_dropped(media.presentation, media.source);
        }
        snapshot.generation = self.generation;
        *self
            .snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
    }

    pub(crate) fn queue_media(&mut self, mut media: BridgeMedia) -> bool {
        media.generation = self.generation;
        let delivery_id = media.delivery_id;
        let presentation = media.presentation;
        let source = media.source;
        if self.stopped.load(Ordering::Acquire) || !self.admitted_sources.contains(&media.source) {
            self.mark_dropped(delivery_id);
            self.mark_presentation_dropped(presentation, source);
            return false;
        }
        let Some(wakeup) = &self.media_wakeup else {
            self.mark_dropped(delivery_id);
            self.mark_presentation_dropped(presentation, source);
            return false;
        };
        let queued = self
            .media
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(media, self.queue_records_per_track)
            .is_ok();
        if !queued {
            self.mark_dropped(delivery_id);
            self.mark_presentation_dropped(presentation, source);
            if delivery_id == 0 && presentation == 0 {
                // A partial retained body cannot be resumed. Retire this attachment rather than
                // leave its subscriber waiting forever for a completion that cannot arrive.
                self.stopped.store(true, Ordering::Release);
                (self.cancel)();
            }
            return false;
        }
        let _ = wakeup.try_send(());
        true
    }

    fn mark_dropped(&self, delivery_id: u64) {
        self.queue_drops.fetch_add(1, Ordering::Relaxed);
        if delivery_id == 0 {
            return;
        }
        let mut dropped = self
            .dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dropped.len() >= BRIDGE_DROPPED_IDS && !dropped.contains(&delivery_id) {
            drop(dropped);
            self.stopped.store(true, Ordering::Release);
            (self.cancel)();
            return;
        }
        dropped.insert(delivery_id);
    }

    fn mark_presentation_dropped(&self, correlation: u64, source: BridgeSourceKey) {
        if correlation == 0 {
            return;
        }
        let mut queues = self
            .media
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The server can hold only 64 original copies; duplicates are chunk IDs.
        if queues.dropped_presentations.len() >= BRIDGE_PRESENTATIONS
            && !queues.dropped_presentations.contains_key(&correlation)
        {
            drop(queues);
            self.stopped.store(true, Ordering::Release);
            (self.cancel)();
            return;
        }
        queues.dropped_presentations.insert(correlation, source);
    }
}

impl BridgeWorker {
    /// The worker stopped itself because the outer media endpoints are unreachable.
    fn gave_up(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Retire the outer bridge and keep the client attached, without media. Unlike `stop`, this
    /// never cancels the client's session connection.
    fn abandon(mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.stopped.store(true, Ordering::Release);
        self.media_wakeup.take();
        (self.release_bridge)();
        let _ = thread.join();
    }

    fn stop(&mut self) {
        let Some(thread) = self.thread.take() else {
            return;
        };
        // Cancellation must wake the current control request before we join.
        self.stopped.store(true, Ordering::Release);
        self.media_wakeup.take();
        (self.cancel)();
        (self.release_bridge)();
        let _ = thread.join();
    }
}

impl Drop for BridgeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn new_bridge_instance_id() -> io::Result<u64> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(u64::from_le_bytes(bytes) | 1)
}

fn send_bridge_trace(
    client_writer: &BridgeClientSender,
    bridge_instance_id: u64,
    trace_started: Instant,
    source: Option<BridgeSourceKey>,
    kind: MediaTraceKind,
) {
    let _ = client_writer.send(ClientMessage::BridgeTrace {
        bridge_instance_id,
        event: BridgeMediaTraceEvent {
            origin_monotonic_us: u64::try_from(trace_started.elapsed().as_micros())
                .unwrap_or(u64::MAX),
            source,
            kind,
        },
    });
}

fn pack_cell_size(display: vivid_sdk::presenter::DisplayMetrics) -> u32 {
    u32::from(display.cell_width) | (u32::from(display.cell_height) << 16)
}

fn apply_cell_size(display: &mut vivid_sdk::presenter::DisplayMetrics, packed: u32) {
    display.cell_width = packed as u16;
    display.cell_height = (packed >> 16) as u16;
}

fn reconcile_in_place_keyframe_recoveries(
    armed: &mut HashSet<BridgeSourceKey>,
    observed: &mut HashSet<BridgeSourceKey>,
    current_sources: &HashSet<BridgeSourceKey>,
    needing_keyframes: &HashSet<BridgeSourceKey>,
) -> HashSet<BridgeSourceKey> {
    armed.retain(|source| current_sources.contains(source));
    observed.retain(|source| armed.contains(source));
    observed.extend(armed.intersection(needing_keyframes).copied());
    // Keep completed sources armed through this projection. The falling-edge snapshot is also the
    // one that carries the producer's advanced decoder-reset serial; clearing here makes that
    // serial look like a fresh seek and replaces the decoder that just requested recovery.
    observed.difference(needing_keyframes).copied().collect()
}

fn finish_in_place_keyframe_recoveries(
    armed: &mut HashSet<BridgeSourceKey>,
    observed: &mut HashSet<BridgeSourceKey>,
    completed: &HashSet<BridgeSourceKey>,
) {
    for source in completed {
        armed.remove(source);
        observed.remove(source);
    }
}

/// Video resets initiated by the nested producer rather than requested by the outer presenter.
///
/// `ADVANCE_CHANNEL/FLUSH` increments the decoder-reset serial and makes the virtual presenter ask
/// for a keyframe. The producer is already opening that new generation at a random-access unit, so
/// reflecting another `NEED_KEYFRAME` back to it only abandons the seek that is currently in flight.
fn producer_decoder_resets(
    previous: &[BridgeSource],
    current: &[BridgeSource],
    needing_keyframes: &HashSet<BridgeSourceKey>,
) -> HashSet<BridgeSourceKey> {
    current
        .iter()
        .filter(|source| needing_keyframes.contains(&source.key))
        .filter(|source| {
            previous.iter().any(|old| {
                old.key == source.key
                    && old.kind == source.kind
                    && old.live == source.live
                    && source.decoder_reset_serial > old.decoder_reset_serial
            })
        })
        .map(|source| source.key)
        .collect()
}

/// Whether this projection contains only part of an explicitly grouped linked-track timeline
/// discontinuity.
///
/// `ADVANCE_CHANNEL` controls are individually acknowledged, so audio and video necessarily
/// produce intermediate snapshots even though the producer has grouped them with one causation
/// ID. Applying that intermediate state replaces one outer decoder twice and can discard the only
/// replacement pre-roll. Keep the old physical projection until every linked member names the
/// same group; newer snapshots supersede the deferred one and exact reset-serial gates keep their
/// media parked meanwhile.
fn grouped_discontinuity_is_incomplete(
    previous: &[BridgeSource],
    current: &[BridgeSource],
) -> bool {
    current.iter().any(|audio| {
        let BridgeSourceKind::Audio {
            linked_video: Some(video_key),
            ..
        } = audio.kind
        else {
            return false;
        };
        let Some(video) = current.iter().find(|source| source.key == video_key) else {
            return false;
        };
        let Some(previous_audio) = previous.iter().find(|source| source.key == audio.key) else {
            return false;
        };
        let Some(previous_video) = previous.iter().find(|source| source.key == video.key) else {
            return false;
        };
        let audio_changed = audio.decoder_reset_serial > previous_audio.decoder_reset_serial;
        let video_changed = video.decoder_reset_serial > previous_video.decoder_reset_serial;
        let group = audio_changed
            .then_some(audio.causation_id)
            .flatten()
            .or_else(|| video_changed.then_some(video.causation_id).flatten());
        group.is_some_and(|group| {
            audio.causation_id != Some(group) || video.causation_id != Some(group)
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProjectionRetryDecision {
    replace_session: bool,
    delay: Duration,
}

/// Choose a bounded recovery escalation after a projection mutation failed.
///
/// Re-submitting one fresh snapshot is useful for a source-scoped recovery because the first
/// attempt can have consumed a concurrent track-loss edge. Repeating that same in-place mutation
/// indefinitely is not: rebuilds are stateful, so a hard error can leave the outer bridge partly
/// reconciled. Escalate the second consecutive source-scoped failure to a fresh outer session and
/// retain that decision until some projection applies successfully. `WouldBlock` gets a slightly
/// larger allowance because it specifically means the outer presentation target is still moving.
/// Consecutive refused or missing outer sockets mean the presenter is gone, as with an SSH
/// forward whose local end no longer listens, rather than a display change that settles.
fn outer_endpoint_unreachable(consecutive_failures: u32, error_kind: io::ErrorKind) -> bool {
    consecutive_failures >= OUTER_UNREACHABLE_ATTEMPTS
        && matches!(
            error_kind,
            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
        )
}

/// Consecutive projection failures with an unreachable outer endpoint before media is given up for
/// this attachment.
const OUTER_UNREACHABLE_ATTEMPTS: u32 = 2;

/// Make the session answer in `delay`, so the reader thread of an idle session looks at its
/// timers. One short-lived thread per retry; it ends as soon as the connection does.
fn wake_after(writer: &SharedWriter, delay: Duration) {
    let writer = Arc::clone(writer);
    let _ = thread::Builder::new()
        .name("vvmux-media-retry".into())
        .spawn(move || {
            thread::sleep(delay);
            let _ = send_client(&writer, &ClientMessage::Ping);
        });
}

/// How long a client that gave up on media waits before trying the outer endpoints again.
const OUTER_MEDIA_RETRY: Duration = Duration::from_secs(5);

fn projection_retry_decision(
    consecutive_failures: u32,
    error_kind: io::ErrorKind,
    source_scoped_recovery: bool,
    already_replacing: bool,
) -> ProjectionRetryDecision {
    let replace_session = already_replacing
        || if error_kind == io::ErrorKind::WouldBlock {
            consecutive_failures >= 4
        } else if source_scoped_recovery {
            consecutive_failures >= 2
        } else {
            true
        };
    let exponent = consecutive_failures.saturating_sub(1).min(5);
    let delay_ms = 10_u64.saturating_mul(1_u64 << exponent).min(250);
    ProjectionRetryDecision {
        replace_session,
        delay: Duration::from_millis(delay_ms),
    }
}

fn reconcile_requested_virtual_keyframes(
    requested: &mut HashSet<BridgeSourceKey>,
    needing_keyframes: &HashSet<BridgeSourceKey>,
    producer_resets: &HashSet<BridgeSourceKey>,
) {
    requested.retain(|source| needing_keyframes.contains(source));
    requested.extend(producer_resets.iter().copied());
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads the client loop's independently owned state"
)]
fn run_bridge_worker(
    mut bridge: vivid_gateway::OuterBridge,
    client_writer: BridgeClientSender,
    receiver: mpsc::Receiver<()>,
    media_queues: Arc<Mutex<TrackMediaQueues>>,
    snapshot: Arc<Mutex<Option<BridgeSnapshot>>>,
    dropped: Arc<Mutex<HashSet<u64>>>,
    queue_drops: Arc<AtomicU64>,
    stopped: Arc<AtomicBool>,
    mut bridge_instance_id: u64,
    presenter_cell_size: Option<Arc<AtomicU32>>,
    queue_records_per_track: usize,
) {
    let trace_started = Instant::now();
    let mut diagnostic_generation = bridge.diagnostic_instance_generation();
    send_bridge_trace(
        &client_writer,
        bridge_instance_id,
        trace_started,
        None,
        MediaTraceKind::BridgeClientAttached { vivid: true },
    );
    let mut metrics = crate::metrics::BridgeMetrics::default();
    let _ = client_writer.send(ClientMessage::FileDrop {
        bridge_instance_id,
        message: crate::ipc::FileDropInput::Capability(bridge.file_drop_capable()),
    });
    let _ = client_writer.send(ClientMessage::OverlayHostProfiles {
        bridge_instance_id,
        profiles: bridge.overlay_host_profiles(),
    });
    let mut metrics_reported_at = Instant::now();
    let mut traced_queue_drops = 0_u64;
    // Diagnostic only: which form the in-flight raster body for each source uses.
    let mut raster_forms = HashMap::<BridgeSourceKey, bool>::new();
    let mut active_generation = 0;
    let mut minimum_media_generation = HashMap::<BridgeSourceKey, u64>::new();
    let mut retained_rehydration = HashSet::<BridgeSourceKey>::new();
    let mut active_surfaces = Vec::new();
    let mut active_sources = Vec::<BridgeSource>::new();
    let mut active_nodes = Vec::new();
    let mut started_sources = HashSet::new();
    // A paused timed source normally rejects further media once it has started. Recovery is the
    // exception: Vyu must pre-roll the replacement video and linked audio tracks before it can
    // publish the new PLAY.
    let mut recovering_sources = HashSet::new();
    // `videos_needing_keyframes` is level-triggered projection state. Convert it to one request
    // per recovery episode: media-only revisions can otherwise enqueue hundreds of identical
    // requests before the first keyframe delivery acknowledgement reaches the session actor.
    let mut requested_virtual_keyframes = HashSet::<BridgeSourceKey>::new();
    // The bridge proactively requests a keyframe before replacing a recovering decoder. The new
    // outer channel can report its own initial NEED_KEYFRAME after that keyframe was already sent
    // and acknowledged; forwarding it would start a second recovery before PLAY and consume the
    // replacement track's only pre-roll grant. Keep that initial request damped until the
    // authoritative recovery PLAY completes.
    let mut recovery_handoffs = HashSet::<BridgeSourceKey>::new();
    // A keyframe request read from the current outer track recovers that decoder in place. The
    // virtual presenter exposes every pending request through `videos_needing_keyframes`, but
    // rebuilding for this one would destroy the decoder that asked, replay the same retained
    // keyframe, and turn lateness into an endless replacement loop.
    let mut in_place_keyframe_recoveries = HashSet::<BridgeSourceKey>::new();
    // A queued projection can predate the request above. Do not mistake that stale absence for the
    // falling edge that completes recovery until a snapshot has first exposed the rising edge.
    let mut observed_in_place_keyframe_recoveries = HashSet::<BridgeSourceKey>::new();
    let mut desynchronized_sources = HashSet::new();
    let mut force_sources = false;
    let mut window_actions = window_actions::Actions::default();
    let mut force_replacement = false;
    let mut file_drops = file_drops::FileDrops::default();
    let mut file_route_enabled = bridge.file_drop_capable();
    let mut document_sequence = 0_u64;
    let mut consecutive_projection_failures = 0_u32;
    let mut deferred: Option<BridgeMedia> = None;
    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }
        if file_route_enabled
            && let Err(error) = file_drops.service(
                &mut bridge,
                bridge_instance_id,
                &media_queues,
                &client_writer,
            )
        {
            log::warn!(event = "client.file_drop.unavailable", kind:? = error.kind(); "file relay unavailable on this attachment");
            file_route_enabled = false;
            let _ = bridge.sync_file_drop_bindings(&[], None);
            let _ = client_writer.send(ClientMessage::FileDrop {
                bridge_instance_id,
                message: crate::ipc::FileDropInput::Capability(false),
            });
            file_drops = file_drops::FileDrops::default();
        }
        if let Ok(packets) = bridge.take_microphone_packets() {
            for MicrophonePacket {
                source,
                generation,
                packet: bytes,
            } in packets
            {
                let _ = client_writer.send(ClientMessage::Microphone {
                    bridge_instance_id,
                    source,
                    generation,
                    bytes,
                });
            }
        }
        let input = bridge.take_overlay_input_with_epochs();
        if input.is_err() {
            force_sources = true;
            force_replacement = true;
            let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                reset_outer_session: true,
            });
        }
        let mut reports = bridge.take_presentation_reports();
        let dropped_reports = {
            let mut queues = media_queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queues
                .dropped_presentations
                .drain()
                .map(|(correlation, source)| vivid_gateway::PresentationReport {
                    correlation,
                    source,
                    outcome: None,
                })
                .collect::<Vec<_>>()
        };
        reports.extend(dropped_reports);
        if forward_overlay_observations(
            &client_writer,
            bridge_instance_id,
            reports,
            input.unwrap_or_default(),
        )
        .is_err()
        {
            (client_writer.1)();
            break;
        }
        let documents = (|| -> io::Result<()> {
            for input in bridge.take_overlay_document_input() {
                if let Some(external) = input.into_external()? {
                    document_sequence = document_sequence
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("document sequence exhausted"))?;
                    if let Some(input) = crate::document_input::DocumentInput::encode(
                        external,
                        bridge_instance_id,
                        document_sequence,
                    )? {
                        client_writer.send(ClientMessage::DocumentInput(input))?;
                    }
                }
            }
            Ok(())
        })();
        if documents.is_err() {
            (client_writer.1)();
            break;
        }
        if let Some(body) = bridge.take_overlay_environment() {
            let _ = client_writer.send(ClientMessage::OverlayEnvironment {
                bridge_instance_id,
                body,
            });
        }
        match bridge.service_session_events() {
            Ok(Some(display)) => {
                if let Some(cell_size) = &presenter_cell_size {
                    cell_size.store(pack_cell_size(display), Ordering::Release);
                }
                let _ = client_writer.send(ClientMessage::Resize(display));
            }
            Ok(None) => {}
            Err(_) => {
                force_sources = true;
                force_replacement = true;
                let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                    reset_outer_session: true,
                });
            }
        }
        if bridge
            .retry_pending_activation()
            .and_then(|()| bridge.retry_pending_playback())
            .is_err()
        {
            force_sources = true;
            force_replacement = true;
            let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                reset_outer_session: true,
            });
        }
        let mut eos_blocked = media_queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source_keys();
        if let Some(media) = &deferred {
            eos_blocked.insert(media.source);
        }
        bridge.flush_pending_eos(&eos_blocked);
        // Report on a coarse interval rather than per record: this is diagnostic traffic and must
        // never compete with media for the client connection.
        if metrics_reported_at.elapsed() >= METRICS_REPORT_INTERVAL {
            metrics.client_queue_drops = queue_drops.load(Ordering::Relaxed);
            if metrics.client_queue_drops > traced_queue_drops {
                send_bridge_trace(
                    &client_writer,
                    bridge_instance_id,
                    trace_started,
                    None,
                    MediaTraceKind::QueueDrops {
                        dropped: metrics.client_queue_drops - traced_queue_drops,
                        total: metrics.client_queue_drops,
                    },
                );
                traced_queue_drops = metrics.client_queue_drops;
            }
            let _ = client_writer.send(ClientMessage::BridgeMetrics(metrics));
            metrics_reported_at = Instant::now();
        }
        let media_completions = bridge.take_media_completions();
        let playback_may_be_ready = media_completions.iter().any(|outcome| outcome.delivered);
        for DeliveryOutcome {
            delivery_id,
            delivered,
            object_id,
            ..
        } in media_completions
        {
            if delivery_id != 0 {
                acknowledge_bridge_delivery(&client_writer, delivery_id, delivered);
            } else {
                // Retained hydration carries no delivery ID, so its success would otherwise be
                // invisible to the server. Report it: a retained image reaching the outer
                // presenter is the moment it is genuinely presented, and a producer waiting on
                // first visible presentation must not be released before then.
                if let Some(source) = bridge.source_for_outer_object(object_id) {
                    let _ = client_writer.send(ClientMessage::BridgeRetainedResult {
                        bridge_instance_id,
                        source,
                        delivered,
                    });
                }
            }
        }
        if playback_may_be_ready && bridge.retry_pending_playback().is_err() {
            force_sources = true;
            force_replacement = true;
            let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                reset_outer_session: true,
            });
        }
        // The outer control connection is serviced here so the bridge keeps naming the target the
        // outer terminal actually has. A resize the bridge never read would make every scene
        // commit stale.
        bridge.poll_outer_session();
        let outer_keyframes = bridge.take_keyframe_requests();
        if !outer_keyframes.is_empty() {
            for request in &outer_keyframes {
                send_bridge_trace(
                    &client_writer,
                    bridge_instance_id,
                    trace_started,
                    Some(request.source),
                    MediaTraceKind::KeyframeRequest {
                        stage: MediaKeyframeStage::OuterRequested,
                        minimum_epoch: request.minimum_epoch,
                        reason: request.reason,
                    },
                );
            }
            let forwarded = outer_keyframes
                .into_iter()
                .filter(|request| !recovery_handoffs.contains(&request.source))
                .collect::<Vec<_>>();
            if !forwarded.is_empty() {
                in_place_keyframe_recoveries.extend(forwarded.iter().map(|request| request.source));
                let _ = client_writer.send(ClientMessage::BridgeNeedKeyframes(forwarded));
            }
        }
        let outer_full_frames = bridge.take_full_frame_requests();
        if !outer_full_frames.is_empty() {
            let _ = client_writer.send(ClientMessage::BridgeNeedFullFrames(outer_full_frames));
        }
        let source_losses = bridge.take_source_losses();
        if !source_losses.is_empty() {
            for source in &source_losses {
                in_place_keyframe_recoveries.remove(source);
                observed_in_place_keyframe_recoveries.remove(source);
                send_bridge_trace(
                    &client_writer,
                    bridge_instance_id,
                    trace_started,
                    Some(*source),
                    MediaTraceKind::TrackLost,
                );
            }
            desynchronized_sources.extend(source_losses);
            force_sources = true;
            let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                reset_outer_session: false,
            });
        }
        for (source, playback) in bridge.take_playback_states() {
            let _ = client_writer.send(ClientMessage::BridgePlaybackState {
                bridge_instance_id,
                decoder_reset_serial: playback.decoder_reset_serial,
                source,
                state: playback.clock.into(),
                eos_state: playback.eos.into(),
            });
        }
        for (source, position) in bridge.take_positions() {
            let _ = client_writer.send(ClientMessage::BridgePosition {
                bridge_instance_id,
                source,
                position,
            });
        }
        for (source, hold) in bridge.take_playback_holds() {
            let _ = client_writer.send(ClientMessage::BridgeHold {
                bridge_instance_id,
                source,
                hold,
            });
        }
        for (source, decoder_reset_serial) in bridge.take_source_errors() {
            let _ = client_writer.send(ClientMessage::BridgeIncompatiblePlayback {
                bridge_instance_id,
                source,
                decoder_reset_serial,
            });
        }
        let pending = snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut pending) = pending {
            if let Ok(changed) =
                bridge.set_external_overlay_input_epochs(&pending.overlay_input_epochs)
            {
                force_sources |= changed;
            } else {
                if !stopped.load(Ordering::Acquire) {
                    (client_writer.1)();
                }
                break;
            }
            if let Err(error) = bridge.sync_microphones(&pending.microphones) {
                log::warn!(
                    event = "client.microphone.failure",
                    error:% = error;
                    "microphone relay unavailable"
                );
            }
            if grouped_discontinuity_is_incomplete(&active_sources, &pending.tracks) {
                // Do not acknowledge this partial generation. The paired control mutation wakes
                // the worker with a newer authoritative snapshot; acknowledging only that complete
                // snapshot releases both exact decoder-reset serials together, including over a
                // delayed vvssh hop.
                continue;
            }
            if force_replacement {
                in_place_keyframe_recoveries.clear();
                observed_in_place_keyframe_recoveries.clear();
            }
            // Ask the producer for the replacement decoder's keyframe before rebuilding that
            // decoder. The server processes this message before BridgeApplied on the same IPC
            // stream and keeps timed ingress parked until the latter, so an already-blocked old
            // packet cannot overtake the recovery request.
            let needing_virtual_keyframes = pending
                .videos_needing_keyframes
                .iter()
                .copied()
                .collect::<HashSet<_>>();
            let current_sources = pending
                .tracks
                .iter()
                .map(|track| track.key)
                .collect::<HashSet<_>>();
            // ADVANCE_CHANNEL/FLUSH is Vyu's answer to an outer NEED_KEYFRAME as well as the
            // mechanism used by a user seek. Only the former is armed above. Adopt its serial in
            // the current physical track before comparing projections, so the response cannot be
            // mistaken for another user seek and close media already queued to that track.
            for source in &pending.tracks {
                if !in_place_keyframe_recoveries.contains(&source.key) {
                    continue;
                }
                let Some(active) = active_sources
                    .iter_mut()
                    .find(|active| active.key == source.key)
                else {
                    continue;
                };
                if active.kind != source.kind
                    || active.live != source.live
                    || source.decoder_reset_serial <= active.decoder_reset_serial
                {
                    continue;
                }
                if bridge
                    .acknowledge_outer_requested_decoder_reset(
                        source.key,
                        source.decoder_reset_serial,
                    )
                    .is_ok()
                {
                    active.decoder_reset_serial = source.decoder_reset_serial;
                    observed_in_place_keyframe_recoveries.insert(source.key);
                }
            }
            let completed_in_place_keyframe_recoveries = reconcile_in_place_keyframe_recoveries(
                &mut in_place_keyframe_recoveries,
                &mut observed_in_place_keyframe_recoveries,
                &current_sources,
                &needing_virtual_keyframes,
            );
            let producer_resets = producer_decoder_resets(
                &active_sources,
                &pending.tracks,
                &needing_virtual_keyframes,
            );
            let newly_recovering_sources = needing_virtual_keyframes
                .difference(&recovering_sources)
                .filter(|source| !in_place_keyframe_recoveries.contains(source))
                .copied()
                .collect::<HashSet<_>>();
            reconcile_requested_virtual_keyframes(
                &mut requested_virtual_keyframes,
                &needing_virtual_keyframes,
                &producer_resets,
            );
            // A producer reset already has its replacement keyframe parked on the
            // generation-aware projection gate. Remember that for the whole rising recovery
            // edge, not only this serial-change snapshot: a later snapshot can still report the
            // keyframe need after `active_sources` has adopted the serial. Sending reason 5 then
            // makes Vyu abandon the healthy seek and rewind the same GOP a second time.
            let mut early_keyframes = pending
                .videos_needing_keyframes
                .iter()
                .copied()
                .filter(|source| !in_place_keyframe_recoveries.contains(source))
                // A higher producer reset serial is the request's answer, not a transport loss.
                // Rebuild the outer decoder below, but let the already-opening generation supply
                // its keyframe instead of forcing Vyu to reset the same ordinary seek twice.
                .filter(|source| !producer_resets.contains(source))
                .filter(|source| requested_virtual_keyframes.insert(*source))
                .map(|source| BridgeKeyframeRequest {
                    source,
                    minimum_epoch: None,
                    // The gateway raises the minimum epoch for this replacement handoff, so no
                    // same-epoch keyframe queued under the detached presenter can satisfy it.
                    reason: vivid_sdk::presenter::KEYFRAME_REASON_TRANSPORT_LOSS,
                })
                .collect::<Vec<_>>();
            early_keyframes.sort_by_key(|request| {
                (
                    request.source.producer,
                    request.source.context,
                    request.source.surface,
                    request.source.track,
                )
            });
            if !early_keyframes.is_empty() {
                let _ = client_writer.send(ClientMessage::BridgeNeedKeyframes(early_keyframes));
            }
            let recovering_surfaces = needing_virtual_keyframes
                .iter()
                .map(|source| (source.producer, source.context, source.surface))
                .collect::<HashSet<_>>();
            let replacement_recovery_surfaces = needing_virtual_keyframes
                .difference(&in_place_keyframe_recoveries)
                .map(|source| (source.producer, source.context, source.surface))
                .collect::<HashSet<_>>();
            // Recovery is surface-coherent: linked audio and every video follower belong to the
            // same handoff as the requested keyframe. Keep accepting their paused pre-roll after
            // the virtual presenter reports that the keyframe reached the outer track. That
            // acknowledgement clears `videos_needing_keyframes` before the producer's later PLAY,
            // and over vvssh the falling-edge snapshot can arrive well before the remaining bulk
            // packets. Dropping those packets creates a reference gap, so the physical decoder
            // asks for another keyframe and the bridge rebuilds the same tracks forever.
            recovery_handoffs.extend(pending.tracks.iter().filter_map(|source| {
                (replacement_recovery_surfaces.contains(&(
                    source.key.producer,
                    source.key.context,
                    source.key.surface,
                )) && matches!(
                    &source.kind,
                    BridgeSourceKind::Video { .. } | BridgeSourceKind::Audio { .. }
                ))
                .then_some(source.key)
            }));
            for source in &mut pending.tracks {
                if replacement_recovery_surfaces.contains(&(
                    source.key.producer,
                    source.key.context,
                    source.key.surface,
                )) {
                    // Do not transiently start a replacement surface with the stale pre-handoff
                    // PLAY. Vyu publishes an exact recovery PLAY before its keyframe; keeping the
                    // rebuilt tracks paused makes that the only clock the new presenter observes.
                    source.playing = false;
                }
            }
            let change = if force_sources || !newly_recovering_sources.is_empty() {
                ProjectionChange::Sources
            } else {
                compare_projection(
                    &active_surfaces,
                    &active_sources,
                    &active_nodes,
                    &pending.surfaces,
                    &pending.tracks,
                    &pending.nodes,
                )
            };
            let mut recreated = HashSet::new();
            let source_scoped_recovery =
                !desynchronized_sources.is_empty() || !newly_recovering_sources.is_empty();
            if change == ProjectionChange::Sources && force_replacement {
                metrics.session_replacements = metrics.session_replacements.saturating_add(1);
            }
            let applied = match change {
                ProjectionChange::PlaybackOnly => {
                    bridge.update_playback(&active_sources, &pending.tracks)
                }
                // Scene-only changes (occlusion fragments, node moves) reconcile nodes in the
                // current outer session: no pause, no source work, no retained-body replay,
                // no keyframe request. A global pause here would stall playback because
                // nothing re-issues PLAY for sources that were not recreated.
                ProjectionChange::SceneOnly => bridge
                    .update_nodes(&pending.nodes)
                    .and_then(|()| bridge.update_playback(&active_sources, &pending.tracks)),
                ProjectionChange::Sources => {
                    let result = if force_replacement {
                        bridge.replace_session(&pending.surfaces, &pending.tracks, &pending.nodes)
                    } else {
                        bridge.rebuild_resetting(
                            &pending.surfaces,
                            &pending.tracks,
                            &pending.nodes,
                            &newly_recovering_sources,
                        )
                    };
                    result.map(|sources| recreated = sources)
                }
            };
            if let Err(error) = applied {
                // A display generation can change between BEGIN_TXN and COMMIT_TXN. The bridge
                // retries that transaction in place; if the display remains unsettled through its
                // bounded retry window, request a fresh authoritative projection without tearing
                // down healthy sources or replacing the presenter session.
                consecutive_projection_failures = consecutive_projection_failures.saturating_add(1);
                let retry = projection_retry_decision(
                    consecutive_projection_failures,
                    error.kind(),
                    source_scoped_recovery,
                    force_replacement,
                );
                force_sources = true;
                force_replacement = retry.replace_session;
                log::warn!(
                    event = "client.projection.failure",
                    attempt = consecutive_projection_failures,
                    replace_session = retry.replace_session,
                    error:% = error;
                    "outer media projection failed"
                );
                if outer_endpoint_unreachable(consecutive_projection_failures, error.kind()) {
                    // Retrying cannot help, and meanwhile the session keeps filling the media
                    // queue until an overflow cancels the whole client. Give up on media alone;
                    // the terminal session is unaffected by an unreachable presenter.
                    log::warn!(
                        event = "client.projection.unreachable";
                        "outer media endpoints unreachable; media disabled"
                    );
                    stopped.store(true, Ordering::Release);
                    // Wake the reader thread, which retires this worker on its next message.
                    let _ = client_writer.send(ClientMessage::Ping);
                    break;
                }
                let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
                    reset_outer_session: retry.replace_session,
                });
                thread::sleep(retry.delay);
                continue;
            }
            consecutive_projection_failures = 0;
            file_drops.projection_changed = true;
            let next_generation = bridge.diagnostic_instance_generation();
            if next_generation != diagnostic_generation {
                diagnostic_generation = next_generation;
                file_route_enabled = bridge.file_drop_capable();
                file_drops = file_drops::FileDrops::default();
                bridge_instance_id = bridge_instance_id.wrapping_add(2);
                send_bridge_trace(
                    &client_writer,
                    bridge_instance_id,
                    trace_started,
                    None,
                    MediaTraceKind::BridgeClientAttached { vivid: true },
                );
                let _ = client_writer.send(ClientMessage::FileDrop {
                    bridge_instance_id,
                    message: crate::ipc::FileDropInput::Capability(bridge.file_drop_capable()),
                });
                let _ = client_writer.send(ClientMessage::OverlayHostProfiles {
                    bridge_instance_id,
                    profiles: bridge.overlay_host_profiles(),
                });
            }
            trace_projection_change(
                &client_writer,
                bridge_instance_id,
                trace_started,
                change,
                &active_sources,
                &pending.tracks,
                &recreated,
                &bridge.attachment_generations(),
            );
            let outer_revision = bridge.mark_projection_applied();
            let outer_attachment_generations = bridge.attachment_generations();
            let mut recreated_retained_sources = pending
                .tracks
                .iter()
                .filter(|source| {
                    recreated.contains(&source.key)
                        && matches!(
                            source.kind,
                            BridgeSourceKind::Raster { .. }
                                | BridgeSourceKind::Image { .. }
                                | BridgeSourceKind::VectorScene { .. }
                        )
                })
                .map(|source| source.key)
                .collect::<Vec<_>>();
            recreated_retained_sources.sort_by_key(|source| {
                (
                    source.producer,
                    source.context,
                    source.surface,
                    source.track,
                )
            });
            if change == ProjectionChange::Sources {
                let current = pending
                    .tracks
                    .iter()
                    .map(|source| source.key)
                    .collect::<HashSet<_>>();
                minimum_media_generation.retain(|source, _| current.contains(source));
                retained_rehydration.retain(|source| current.contains(source));
                for source in pending
                    .tracks
                    .iter()
                    .filter(|source| recreated.contains(&source.key))
                {
                    started_sources.remove(&source.key);
                    minimum_media_generation.insert(source.key, pending.generation);
                    if matches!(
                        source.kind,
                        BridgeSourceKind::Raster { .. }
                            | BridgeSourceKind::Image { .. }
                            | BridgeSourceKind::VectorScene { .. }
                    ) {
                        retained_rehydration.insert(source.key);
                    } else {
                        retained_rehydration.remove(&source.key);
                    }
                }
                started_sources.retain(|source| current.contains(source));
                requested_virtual_keyframes.retain(|source| current.contains(source));
            }
            // Arm retained acceptance before acknowledging the projection. The session can answer
            // this acknowledgement immediately with a source-scoped retained replay.
            let _ = client_writer.send(ClientMessage::BridgeApplied {
                bridge_instance_id,
                virtual_revision: pending.virtual_revision,
                outer_revision,
                outer_attachment_generations,
                recreated_retained_sources,
            });
            force_sources = false;
            force_replacement = false;
            active_generation = pending.generation;
            let mut keyframes = HashMap::new();
            keyframes.extend(desynchronized_sources.drain().filter_map(|source| {
                pending
                    .tracks
                    .iter()
                    .any(|candidate| {
                        candidate.key == source
                            && matches!(&candidate.kind, BridgeSourceKind::Video { .. })
                    })
                    .then_some((
                        source,
                        BridgeKeyframeRequest {
                            source,
                            minimum_epoch: None,
                            reason: vivid_sdk::presenter::KEYFRAME_REASON_DECODER_ERROR,
                        },
                    ))
            }));
            if change == ProjectionChange::Sources {
                keyframes.extend(pending.tracks.iter().filter_map(|source| {
                    (recreated.contains(&source.key)
                        && source.playing
                        && !requested_virtual_keyframes.contains(&source.key)
                        && matches!(source.kind, BridgeSourceKind::Video { .. }))
                    .then_some((
                        source.key,
                        BridgeKeyframeRequest {
                            source: source.key,
                            minimum_epoch: None,
                            reason: vivid_sdk::presenter::KEYFRAME_REASON_INITIAL,
                        },
                    ))
                }));
            }
            active_surfaces = pending.surfaces;
            active_sources = pending.tracks;
            active_nodes = pending.nodes;
            finish_in_place_keyframe_recoveries(
                &mut in_place_keyframe_recoveries,
                &mut observed_in_place_keyframe_recoveries,
                &completed_in_place_keyframe_recoveries,
            );
            recovering_sources = active_sources
                .iter()
                .filter(|source| {
                    recovering_surfaces.contains(&(
                        source.key.producer,
                        source.key.context,
                        source.key.surface,
                    )) && matches!(
                        source.kind,
                        BridgeSourceKind::Video { .. } | BridgeSourceKind::Audio { .. }
                    )
                })
                .map(|source| source.key)
                .collect();
            recovery_handoffs.retain(|source| {
                active_sources
                    .iter()
                    .any(|candidate| candidate.key == *source)
                    && (needing_virtual_keyframes.contains(source)
                        || !source_is_playing(&active_sources, *source))
            });
            started_sources.extend(
                active_sources
                    .iter()
                    .filter(|source| source_is_playing(&active_sources, source.key))
                    .map(|source| source.key),
            );
            if !keyframes.is_empty() {
                let mut keyframes = keyframes.into_values().collect::<Vec<_>>();
                keyframes.sort_by_key(|request| {
                    (
                        request.source.producer,
                        request.source.context,
                        request.source.surface,
                        request.source.track,
                    )
                });
                let _ = client_writer.send(ClientMessage::BridgeNeedKeyframes(keyframes));
            }
            // Fall through to the media queue rather than restarting the loop. The projection is
            // current as of here, so the queued records can be applied against it, and a session
            // that keeps publishing snapshots - an outer resize does, once per relayout - must not
            // be able to postpone them indefinitely. A queue that never drains stays full, and a
            // full queue drops records, and every dropped record asks for another snapshot: the
            // starvation would sustain itself and strand the record whose delivery a nested
            // producer is waiting on.
        }

        if window_actions
            .poll(
                &mut bridge,
                &media_queues,
                &client_writer,
                bridge_instance_id,
            )
            .is_err()
        {
            if !stopped.load(Ordering::Acquire) {
                (client_writer.1)();
            }
            break;
        }
        for (id, response) in bridge.take_overlay_host_replies() {
            if let Some(binding) = window_actions.reply(&media_queues, id) {
                let _ = client_writer.send(ClientMessage::WindowActionReply {
                    bridge_instance_id: binding,
                    id,
                    response: response.map_err(|error| error.to_string()),
                });
                continue;
            }
            let _ = client_writer.send(ClientMessage::OverlayHostReply {
                bridge_instance_id,
                id,
                response: response.map_err(|error| error.to_string()),
            });
        }
        let host_request = {
            let mut queues = media_queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queues
                .host_requests
                .retain(|(binding, _)| *binding == bridge_instance_id);
            let index = queues.host_requests.iter().position(|(_, request)| {
                bridge.can_service_overlay_host_request(request)
                    && (matches!(
                        request.record_type,
                        vivid_protocol::messages::MEASURE_OVERLAY_TEXT
                            | vivid_protocol::messages::MEASURE_OVERLAY_TEXT_BATCH
                    ) || (!queues
                        .tracks
                        .keys()
                        .chain(deferred.iter().map(|media| &media.source))
                        .any(|source| {
                            source.producer == request.surface.producer
                                && source.context == request.surface.context
                                && source.surface == request.surface.surface
                        })))
            });
            index.and_then(|index| queues.host_requests.remove(index))
        };
        if let Some((_, request)) = host_request {
            let id = request.id;
            if let Err(error) = bridge.start_overlay_host_request(request) {
                let _ = client_writer.send(ClientMessage::OverlayHostReply {
                    bridge_instance_id,
                    id,
                    response: Err(error.to_string()),
                });
            }
        }
        if complete_dropped_deliveries(&client_writer, &dropped) {
            // Reconcile sources on the existing outer session. A record this client could not
            // queue says nothing about the outer session's identities, and replacing it would
            // re-arm the retained replay for every source at once.
            force_sources = true;
        }
        let Some(media) = deferred.take().or_else(|| {
            media_queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_media_where(|media| {
                    if media.presentation != 0 {
                        bridge.can_accept_media_with_presentation(media.source)
                    } else {
                        bridge.can_accept_media(media.source)
                    }
                })
        }) else {
            match receiver.recv_timeout(BRIDGE_IDLE_WAIT) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        };
        if snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
        {
            deferred = Some(media);
            continue;
        }
        if media.generation
            < minimum_media_generation
                .get(&media.source)
                .copied()
                .unwrap_or(0)
        {
            reject_retained_body(&client_writer, bridge_instance_id, &media);
            release_bridge_delivery(&client_writer, media.delivery_id);
            continue;
        }
        if media.generation > active_generation {
            acknowledge_bridge_delivery(&client_writer, media.delivery_id, false);
            reject_retained_body(&client_writer, bridge_instance_id, &media);
            continue;
        }
        let needs_retained = retained_rehydration.contains(&media.source)
            || matches!(
                media.record_type,
                vivid_protocol::messages::VECTOR_FRAME
                    | vivid_protocol::messages::VECTOR_ASSET
                    | vivid_protocol::messages::VECTOR_ASSET_RELEASE
            )
            || (media.record_type == vivid_protocol::messages::RASTER_FRAME
                && active_sources
                    .iter()
                    .any(|source| source.key == media.source && source.live));
        if media.delivery_id == 0 && !needs_retained {
            // Images are immutable, but live raster subscriptions carry successive complete
            // canvases. A redundant immutable body still completes the subscriber's pending send.
            if media.last {
                let _ = client_writer.send(ClientMessage::BridgeRetainedResult {
                    bridge_instance_id,
                    source: media.source,
                    delivered: true,
                });
            }
            continue;
        }
        if !active_sources
            .iter()
            .any(|source| source.key == media.source)
        {
            acknowledge_bridge_delivery(&client_writer, media.delivery_id, false);
            reject_retained_body(&client_writer, bridge_instance_id, &media);
            continue;
        }
        // Timed media for a source that has not started is legitimate pre-roll. OuterBridge
        // acknowledges it after the outer socket write completes,
        // replenishing the virtual presenter's initial grant so Vyu can supply enough linked
        // audio and reordered video to issue PLAY. Media a paused source may not deliver yet was
        // never popped: `source_admits_media_now` leaves it queued rather than retiring it here,
        // because a record dropped mid-stream is a reference gap and the recovery it earns costs
        // the pane its outer tracks - and with them its surface slots - until playback resumes.
        let is_raster = media.record_type == vivid_protocol::messages::RASTER_FRAME;
        // Only the chunk carrying the frame header reveals the form, and the counters are applied
        // on the last chunk, so remember it across a fragmented body.
        if is_raster && media.offset == 0 && media.bytes.len() >= 8 {
            let flags = u32::from_be_bytes(media.bytes[4..8].try_into().expect("checked length"));
            raster_forms.insert(
                media.source,
                flags & vivid_protocol::media::RASTER_FRAME_DELTA != 0,
            );
        }
        let is_raster_delta =
            is_raster && raster_forms.get(&media.source).copied().unwrap_or_default();
        let chunk = MediaChunk {
            delivery_id: media.delivery_id,
            source: media.source,
            record_type: media.record_type,
            offset: media.offset,
            total: media.total,
            last: media.last,
            bytes: media.bytes.clone(),
        };
        let result = if media.presentation == 0 {
            bridge.media_chunk(chunk)
        } else {
            bridge.media_chunk_with_presentation(chunk, media.presentation)
        };
        match result {
            Ok(true) => {
                metrics.outer_media_records = metrics.outer_media_records.saturating_add(1);
                metrics.outer_media_bytes =
                    metrics.outer_media_bytes.saturating_add(media.total.into());
                if is_raster {
                    metrics.inner_raster_bytes = metrics
                        .inner_raster_bytes
                        .saturating_add(media.total.into());
                    if is_raster_delta {
                        metrics.outer_raster_delta_frames =
                            metrics.outer_raster_delta_frames.saturating_add(1);
                    } else {
                        metrics.outer_raster_full_frames =
                            metrics.outer_raster_full_frames.saturating_add(1);
                    }
                }
                if hydrates_retained_source(media.record_type) {
                    // A live raster delivery can be the first body for a newly projected outer
                    // source. It hydrates that source just as retained delivery 0 does, so later
                    // authoritative snapshots must not replay the same frame ID.
                    retained_rehydration.remove(&media.source);
                }
            }
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                let retry = media_queues
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retry_front(media, queue_records_per_track);
                if let Err(media) = retry {
                    acknowledge_bridge_delivery(&client_writer, media.delivery_id, false);
                    reject_retained_body(&client_writer, bridge_instance_id, &media);
                }
            }
            Err(_) => {
                acknowledge_bridge_delivery(&client_writer, media.delivery_id, false);
                reject_retained_body(&client_writer, bridge_instance_id, &media);
                force_sources = true;
            }
        }
    }
    send_bridge_trace(
        &client_writer,
        bridge_instance_id,
        trace_started,
        None,
        MediaTraceKind::BridgeClientDetached,
    );
}

/// Publish observed presentation before input authenticated against the resulting scene.
fn forward_overlay_observations(
    writer: &BridgeClientSender,
    bridge_instance_id: u64,
    reports: Vec<vivid_gateway::PresentationReport>,
    input: Vec<vivid_gateway::ExternalOverlayInput>,
) -> io::Result<()> {
    for report in reports {
        let outcome = report.outcome.map(|outcome| match outcome {
            vivid_protocol::overlay::wire::PresentationOutcome::Presented => 0,
            vivid_protocol::overlay::wire::PresentationOutcome::Superseded => 1,
        });
        writer.send(ClientMessage::BridgePresentation {
            bridge_instance_id,
            correlation: report.correlation,
            source: report.source,
            outcome,
        })?;
    }
    for event in input {
        writer.send(ClientMessage::OverlayInput {
            bridge_instance_id,
            correlation: event.correlation,
            surface: event.surface,
            body: event.body,
        })?;
    }
    Ok(())
}

fn hydrates_retained_source(record_type: u16) -> bool {
    matches!(
        record_type,
        vivid_protocol::messages::RASTER_FRAME | vivid_protocol::messages::IMAGE_DATA
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProjectionChange {
    /// Identical source kinds and identical nodes: apply PLAY/PAUSE transitions only.
    PlaybackOnly,
    /// Identical source kinds but a changed node set or geometry: reconcile nodes in the
    /// current outer session without touching sources.
    SceneOnly,
    /// Source keys or descriptors changed: reconcile sources (and nodes) in the current outer
    /// session; a replacement session is built only after an uncertain reconcile failure.
    Sources,
}

#[cfg(test)]
fn recreated_source_keys(
    previous: &[BridgeSource],
    current: &[BridgeSource],
    replacing_session: bool,
) -> HashSet<BridgeSourceKey> {
    let mut recreated = current
        .iter()
        .filter(|source| {
            replacing_session
                || previous
                    .iter()
                    .find(|old| old.key == source.key)
                    .is_none_or(|old| {
                        old.kind != source.kind
                            || old.decoder_reset_serial != source.decoder_reset_serial
                            || old.live != source.live
                    })
        })
        .map(|source| source.key)
        .collect::<HashSet<_>>();
    loop {
        let before = recreated.len();
        for source in current {
            if let BridgeSourceKind::Audio {
                linked_video: Some(video),
                ..
            } = source.kind
                && recreated.contains(&video)
            {
                recreated.insert(source.key);
            }
        }
        if recreated.len() == before {
            return recreated;
        }
    }
}

fn compare_projection(
    previous_surfaces: &[BridgeSurface],
    previous_sources: &[BridgeSource],
    previous_nodes: &[BridgeNode],
    current_surfaces: &[BridgeSurface],
    current_sources: &[BridgeSource],
    current_nodes: &[BridgeNode],
) -> ProjectionChange {
    let surfaces_unchanged = previous_surfaces.len() == current_surfaces.len()
        && previous_surfaces
            .iter()
            .all(|previous| current_surfaces.contains(previous));
    let sources_unchanged = previous_sources.len() == current_sources.len()
        && previous_sources.iter().all(|previous| {
            current_sources.iter().any(|current| {
                previous.key == current.key
                    && previous.kind == current.kind
                    && previous.decoder_reset_serial == current.decoder_reset_serial
                    && previous.live == current.live
            })
        });
    if !surfaces_unchanged || !sources_unchanged {
        return ProjectionChange::Sources;
    }
    let nodes_unchanged = previous_nodes.len() == current_nodes.len()
        && previous_nodes
            .iter()
            .all(|previous| current_nodes.contains(previous));
    if nodes_unchanged {
        ProjectionChange::PlaybackOnly
    } else {
        ProjectionChange::SceneOnly
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "threads the client loop's independently owned state"
)]
fn trace_projection_change(
    client_writer: &BridgeClientSender,
    bridge_instance_id: u64,
    trace_started: Instant,
    change: ProjectionChange,
    previous: &[BridgeSource],
    current: &[BridgeSource],
    recreated: &HashSet<BridgeSourceKey>,
    attachment_generations: &[(BridgeSourceKey, u64)],
) {
    if change == ProjectionChange::Sources {
        let mut removed = previous
            .iter()
            .filter(|source| !current.iter().any(|next| next.key == source.key))
            .map(|source| source.key)
            .collect::<Vec<_>>();
        removed.sort_by_key(|source| {
            (
                source.producer,
                source.context,
                source.surface,
                source.track,
            )
        });
        for source in removed {
            send_bridge_trace(
                client_writer,
                bridge_instance_id,
                trace_started,
                Some(source),
                MediaTraceKind::OuterTrackRemoved,
            );
        }
    }

    let mut ordered = current.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|source| {
        (
            source.key.producer,
            source.key.context,
            source.key.surface,
            source.key.track,
        )
    });
    for source in ordered {
        if recreated.contains(&source.key) {
            let attachment_generation = attachment_generations
                .iter()
                .find_map(|(key, generation)| (*key == source.key).then_some(*generation))
                .unwrap_or(0);
            send_bridge_trace(
                client_writer,
                bridge_instance_id,
                trace_started,
                Some(source.key),
                MediaTraceKind::OuterTrackRecreated {
                    attachment_generation,
                    playing: source.playing,
                },
            );
            if source.playing {
                send_bridge_trace(
                    client_writer,
                    bridge_instance_id,
                    trace_started,
                    Some(source.key),
                    MediaTraceKind::PlaybackControl {
                        control: MediaPlaybackControl::Play,
                        request: Some(source.play_request),
                    },
                );
            }
            if source.eos_epoch.is_some() {
                send_bridge_trace(
                    client_writer,
                    bridge_instance_id,
                    trace_started,
                    Some(source.key),
                    MediaTraceKind::PlaybackControl {
                        control: MediaPlaybackControl::Eos,
                        request: None,
                    },
                );
            }
            continue;
        }
        let Some(old) = previous.iter().find(|old| old.key == source.key) else {
            continue;
        };
        if old.playing != source.playing
            || (source.playing && old.play_request != source.play_request)
        {
            send_bridge_trace(
                client_writer,
                bridge_instance_id,
                trace_started,
                Some(source.key),
                MediaTraceKind::PlaybackControl {
                    control: if source.playing {
                        MediaPlaybackControl::Play
                    } else {
                        MediaPlaybackControl::Pause
                    },
                    request: source.playing.then_some(source.play_request),
                },
            );
        }
        if old.eos_epoch != source.eos_epoch && source.eos_epoch.is_some() {
            send_bridge_trace(
                client_writer,
                bridge_instance_id,
                trace_started,
                Some(source.key),
                MediaTraceKind::PlaybackControl {
                    control: MediaPlaybackControl::Eos,
                    request: None,
                },
            );
        }
    }
}

#[cfg(test)]
fn recreated_playing_video_sources(
    previous: &[BridgeSource],
    current: &[BridgeSource],
) -> Vec<BridgeSourceKey> {
    current
        .iter()
        .filter(|source| {
            source.playing
                && matches!(
                    &source.kind,
                    vivid_sdk::presenter::BridgeSourceKind::Video { .. }
                )
                && previous
                    .iter()
                    .find(|old| old.key == source.key)
                    .is_none_or(|old| {
                        old.kind != source.kind
                            || old.decoder_reset_serial != source.decoder_reset_serial
                            || old.live != source.live
                    })
        })
        .map(|source| source.key)
        .collect()
}

fn source_is_playing(sources: &[BridgeSource], key: BridgeSourceKey) -> bool {
    let Some(source) = sources.iter().find(|source| source.key == key) else {
        return false;
    };
    if source.playing {
        return true;
    }
    let vivid_sdk::presenter::BridgeSourceKind::Audio {
        linked_video: Some(video),
        ..
    } = &source.kind
    else {
        return false;
    };
    sources
        .iter()
        .any(|source| source.key == *video && source.playing)
}

fn complete_dropped_deliveries(
    client_writer: &BridgeClientSender,
    dropped: &Arc<Mutex<HashSet<u64>>>,
) -> bool {
    let delivery_ids = {
        let mut dropped = dropped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dropped.is_empty() {
            return false;
        }
        dropped.drain().collect::<Vec<_>>()
    };
    let mut retry_snapshot = false;
    for delivery_id in delivery_ids {
        if delivery_id == 0 {
            retry_snapshot = true;
        } else {
            acknowledge_bridge_delivery(client_writer, delivery_id, false);
        }
    }
    if retry_snapshot {
        // A retained body the local queue could not hold has to be replayed, but the outer
        // session that would have received it is still valid. Resetting it would discard every
        // attachment, and an unattached source is replayed on every projection sync: the drop
        // that asked for the reset would produce the replay that overflows the queue again. Ask
        // for the snapshot on the session already in place.
        let _ = client_writer.send(ClientMessage::BridgeSnapshotRetry {
            reset_outer_session: false,
        });
    }
    retry_snapshot
}

/// Report a retained body (delivery 0) this client discarded without delivering it.
///
/// Retained bodies carry no delivery ID, so `acknowledge_bridge_delivery` cannot tell the session
/// they were refused. The session marks each retained body in flight until a result arrives and
/// sends nothing else for that source meanwhile, so a body dropped silently - one stamped before
/// a projection recreated its track, say - strands the source blank until some unrelated
/// snapshot retry. Only the final chunk reports, as it does when a body is delivered.
fn reject_retained_body(
    client_writer: &BridgeClientSender,
    bridge_instance_id: u64,
    media: &BridgeMedia,
) {
    if media.presentation != 0
        && client_writer
            .send(ClientMessage::BridgePresentation {
                bridge_instance_id,
                correlation: media.presentation,
                source: media.source,
                outcome: None,
            })
            .is_err()
    {
        (client_writer.1)();
    }
    if media.delivery_id == 0 && media.last {
        let _ = client_writer.send(ClientMessage::BridgeRetainedResult {
            bridge_instance_id,
            source: media.source,
            delivered: false,
        });
    }
}

fn acknowledge_bridge_delivery(
    client_writer: &BridgeClientSender,
    delivery_id: u64,
    delivered: bool,
) {
    if delivery_id != 0 {
        let _ = client_writer.send(ClientMessage::BridgeMediaAck {
            delivery_id,
            delivered,
        });
    }
}

fn release_bridge_delivery(client_writer: &BridgeClientSender, delivery_id: u64) {
    if delivery_id != 0 {
        let _ = client_writer.send(ClientMessage::BridgeMediaReleased { delivery_id });
    }
}

pub fn kill(name: &str, expect_instance: Option<&str>) -> io::Result<()> {
    let (mut reader, writer) = crate::server::connect(name)?;
    crate::automation::check_instance(&mut reader, &writer, expect_instance)?;
    send_client(&writer, &ClientMessage::Kill)
}

pub fn create_detached(
    name: &str,
    config_path: Option<&Path>,
    layout: Option<&str>,
) -> io::Result<()> {
    let layout_path = resolve_startup_layout(config_path, layout)?;
    if let Ok(()) = crate::server::probe(name) {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "session already exists",
        ))
    } else {
        spawn_server(name, config_path, layout_path.as_ref())?;
        let _ = wait_for_server(name)?;
        Ok(())
    }
}

/// Pick the startup layout for a session that is about to be created.
///
/// An explicit `--layout` wins. Otherwise, pass `startup.toml` or `[general].default_layout`
/// as a fallback for the server to use only when it has no usable snapshot.
/// Only the explicit request is fatal; the two implicit sources report a problem and fall through
/// so a stale or broken file in the config directory can never make `vvmux` unlaunchable.
fn resolve_startup_layout(
    config_path: Option<&Path>,
    explicit: Option<&str>,
) -> io::Result<Option<StartupLayout>> {
    if let Some(value) = explicit {
        let path = crate::layout_file::resolve_path(value)?;
        crate::layout_file::LayoutFile::load(&path)?;
        return Ok(Some(StartupLayout::Explicit(path)));
    }
    if let Some(path) = crate::layout_file::startup_path() {
        match crate::layout_file::LayoutFile::load(&path) {
            Ok(_) => return Ok(Some(StartupLayout::Fallback(path))),
            Err(error) => eprintln!("vvmux: ignoring {}: {error}", path.display()),
        }
    }
    let Some(value) = crate::config::Config::load(config_path)?
        .general
        .default_layout
    else {
        return Ok(None);
    };
    match crate::layout_file::resolve_path(&value).and_then(|path| {
        crate::layout_file::LayoutFile::load(&path)?;
        Ok(path)
    }) {
        Ok(path) => Ok(Some(StartupLayout::Fallback(path))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!("vvmux: default layout {value:?} was not found");
            Ok(None)
        }
        Err(error) => {
            eprintln!("vvmux: ignoring default layout {value:?}: {error}");
            Ok(None)
        }
    }
}

fn spawn_server(
    name: &str,
    config_path: Option<&Path>,
    layout: Option<&StartupLayout>,
) -> io::Result<()> {
    log::info!(
        event = "client.server.spawn",
        session = name,
        config:? = config_path.map(crate::logging::redact_path),
        layout:? = layout.map(|layout| crate::logging::redact_path(layout.path()));
        "spawning session server"
    );
    let result = crate::platform::DaemonLauncher::launch(name, config_path, layout);
    match &result {
        Ok(()) => {
            log::info!(event = "client.server.ready", session = name; "session server reported ready");
        }
        Err(error) => {
            log::error!(event = "client.server.failure", session = name, error:% = error; "session server failed to start");
        }
    }
    result
}

fn wait_for_server(name: &str) -> io::Result<(crate::ipc::RecordReader, SharedWriter)> {
    let started = Instant::now();
    let deadline = started + SERVER_START_WAIT;
    let mut last_error = None;
    let mut attempts = 0_u32;
    while Instant::now() < deadline {
        attempts += 1;
        match crate::server::connect(name) {
            Ok(connection) => {
                log::debug!(
                    event = "client.server.connected",
                    session = name,
                    attempts = attempts,
                    elapsed_ms = started.elapsed().as_millis() as u64;
                    "connected to new server"
                );
                return Ok(connection);
            }
            Err(error) => last_error = Some(error),
        }
        thread::sleep(SERVER_START_POLL);
    }
    let error = last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "server startup timed out"));
    log::error!(
        event = "client.server.timeout",
        session = name,
        attempts = attempts,
        error:% = error;
        "gave up connecting to new server"
    );
    Err(error)
}

fn is_missing_session(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset
    )
}

fn send_client(writer: &SharedWriter, message: &ClientMessage) -> io::Result<()> {
    writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .send_client(message)
}

/// Write `parts` to the terminal as one uninterrupted unit: a single lock, a single flush, and no
/// copy to join them.
fn write_output(output: &Arc<Mutex<Box<dyn Write + Send>>>, parts: &[&[u8]]) -> io::Result<()> {
    let mut output = output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for part in parts {
        output.write_all(part)?;
    }
    output.flush()
}

/// Begin and end a synchronized update (DECSET 2026). A repaint bracketed this way is applied by
/// the outer terminal in one step rather than being shown as it is painted.
const SYNC_UPDATE_BEGIN: &[u8] = b"\x1b[?2026h";
const SYNC_UPDATE_END: &[u8] = b"\x1b[?2026l";

/// Say in the title bar why this terminal shows no media, when it shows none.
fn write_media_role_title(output: &TerminalOutput, vivid: bool, presenter: bool) {
    let title = match (vivid, presenter) {
        (false, _) => "vvmux (text-only media fallback)",
        (true, false) => "vvmux (shared images and rasters)",
        (true, true) => "vvmux (presenting audio/video)",
    };
    write_title(output, title);
}

fn write_title(output: &TerminalOutput, title: &str) {
    let sanitized = title.replace(['\x07', '\x1b'], "");
    output.enqueue_control(format!("\x1b]2;{sanitized}\x1b\\").into_bytes());
}

fn clipboard_control_sequence(text: &str) -> Vec<u8> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x1b\\").into_bytes()
}

/// One unit of work for the terminal writer thread.
enum OutputJob {
    /// A chunk of one server frame. `last` carries the frame's acknowledgement.
    Frame {
        frame_id: u64,
        last: bool,
        bytes: Vec<u8>,
    },
    /// Title, bell, or clipboard bytes, which are not part of the frame diff stream.
    Control(Vec<u8>),
}

fn output_job_len(job: &OutputJob) -> usize {
    let (OutputJob::Frame { bytes, .. } | OutputJob::Control(bytes)) = job;
    bytes.len()
}

#[derive(Default)]
struct OutputQueue {
    jobs: VecDeque<OutputJob>,
    bytes: usize,
    stopped: bool,
}

/// Terminal writes, moved off the thread that dispatches Vivid media.
///
/// Writing to the terminal blocks whenever the outer terminal is behind on reading its PTY. While
/// that write was inline on the reader thread, it also stalled `MediaSnapshot` and `MediaRecord`
/// dispatch, so a busy outer terminal froze the projected scene and video rather than just the
/// text. Frames now queue here and the reader thread returns immediately.
struct TerminalOutput {
    queue: Arc<(Mutex<OutputQueue>, Condvar)>,
    worker: Option<thread::JoinHandle<()>>,
}

/// Bound on queued terminal bytes.
///
/// Frame diffs are incremental, so a queued frame can never be dropped in isolation without
/// corrupting the screen. When the bound is reached the queue is cleared and the server is asked
/// for a full redraw, which is the one supersede that is safe.
const OUTPUT_QUEUE_BYTES: usize = MAX_ATOMIC_RENDER_BYTES;

impl TerminalOutput {
    fn spawn(output: Arc<Mutex<Box<dyn Write + Send>>>, writer: SharedWriter) -> io::Result<Self> {
        let queue = Arc::new((Mutex::new(OutputQueue::default()), Condvar::new()));
        let worker = Arc::clone(&queue);
        let worker = thread::Builder::new()
            .name("vvmux-terminal-output".into())
            .spawn(move || run_terminal_output(&output, &writer, &worker))?;
        Ok(Self {
            queue,
            worker: Some(worker),
        })
    }

    fn enqueue_control(&self, bytes: Vec<u8>) {
        self.push(OutputJob::Control(bytes));
    }

    /// Queue one frame chunk. Returns false when the queue overflowed and the caller must ask the
    /// server to resynchronize with a full redraw.
    fn enqueue_frame(&self, frame_id: u64, full: bool, last: bool, mut bytes: Vec<u8>) -> bool {
        let (lock, signal) = &*self.queue;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The actor sends cleanup once. Preserve it as control output even if a newer full
        // repaint supersedes this frame or output backpressure requests a resynchronization.
        if bytes.starts_with(crate::host_probe::RESET_GRAPHICS) {
            queue.jobs.retain(|job| !matches!(job, OutputJob::Control(bytes) if bytes == crate::host_probe::RESET_GRAPHICS));
            queue.bytes = queue.jobs.iter().map(output_job_len).sum();
            let reset = crate::host_probe::RESET_GRAPHICS.to_vec();
            bytes.drain(..reset.len());
            queue.bytes = queue.bytes.saturating_add(reset.len());
            queue.jobs.push_back(OutputJob::Control(reset));
        }
        // A full redraw makes every earlier diff irrelevant, so it is the one point where the
        // backlog can be discarded without losing screen state.
        if full {
            queue
                .jobs
                .retain(|job| matches!(job, OutputJob::Control(_)));
            // Recompute rather than zero: the retained Control jobs still have their lengths
            // subtracted when they are written, so zeroing here leaves the accounting short and
            // quietly raises the effective queue bound.
            queue.bytes = queue.jobs.iter().map(output_job_len).sum();
        }
        if queue.bytes.saturating_add(bytes.len()) > OUTPUT_QUEUE_BYTES {
            queue.jobs.retain(|job| matches!(job, OutputJob::Control(bytes) if bytes == crate::host_probe::RESET_GRAPHICS));
            queue.bytes = queue.jobs.iter().map(output_job_len).sum();
            signal.notify_one();
            return false;
        }
        queue.bytes = queue.bytes.saturating_add(bytes.len());
        queue.jobs.push_back(OutputJob::Frame {
            frame_id,
            last,
            bytes,
        });
        signal.notify_one();
        true
    }

    fn push(&self, job: OutputJob) {
        let (lock, signal) = &*self.queue;
        let mut queue = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let OutputJob::Control(bytes) = &job {
            queue.bytes = queue.bytes.saturating_add(bytes.len());
        }
        queue.jobs.push_back(job);
        signal.notify_one();
    }

    fn stop(&mut self) {
        let (lock, signal) = &*self.queue;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stopped = true;
        signal.notify_all();
        // No queued upload may reach the primary screen after ClientTerminal's cleanup. Wait
        // for the sole writer before the input loop drops the alternate-screen guard.
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for TerminalOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_terminal_output(
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
    writer: &SharedWriter,
    queue: &Arc<(Mutex<OutputQueue>, Condvar)>,
) {
    let (lock, signal) = &**queue;
    loop {
        let job = {
            let mut state = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    let (OutputJob::Frame { bytes, .. } | OutputJob::Control(bytes)) = &job;
                    state.bytes = state.bytes.saturating_sub(bytes.len());
                    break job;
                }
                if state.stopped {
                    return;
                }
                state = signal
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        match job {
            OutputJob::Frame {
                frame_id,
                last,
                bytes,
            } => {
                // Bracket the repaint in a synchronized update so the outer terminal applies the
                // whole diff at once instead of showing it being painted cell by cell. A frame
                // reaches this queue whole — `RenderAssembler` rejoins the server's chunks before
                // it is enqueued — so the closing bracket can never be separated from the opening
                // one by a discarded job. Uploads precede the bracket: large images must not fill
                // the host's synchronized-update buffer and force a flush halfway through repaint.
                // Virtual placements show nothing until their placeholder cells are repainted.
                let (uploads, repaint) = crate::host_probe::split_uploads(&bytes);
                if write_output(
                    output,
                    &[uploads, SYNC_UPDATE_BEGIN, repaint, SYNC_UPDATE_END],
                )
                .is_err()
                {
                    return;
                }
                // Acknowledge only after the bytes reached the terminal. The server uses this as
                // flow control, so acknowledging on receipt would let it keep producing frames
                // this client has not managed to display.
                if last && send_client(writer, &ClientMessage::RenderAck(frame_id)).is_err() {
                    return;
                }
            }
            OutputJob::Control(bytes) => {
                if write_output(output, &[&bytes]).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    use crate::config::Media as MediaConfig;
    #[cfg(unix)]
    use crate::ipc::{ChannelKind, establish};
    use crate::media::VirtualVivid;
    use image::ImageEncoder;
    use vivid_protocol::media::{self, AudioPacket, VideoPacket};

    #[test]
    fn in_place_keyframe_recovery_ignores_a_stale_falling_edge() {
        let source = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 8,
        };
        let current = HashSet::from([source]);
        let mut armed = HashSet::from([source]);
        let mut observed = HashSet::new();

        let completed = reconcile_in_place_keyframe_recoveries(
            &mut armed,
            &mut observed,
            &current,
            &HashSet::new(),
        );
        assert!(armed.contains(&source));
        assert!(observed.is_empty());
        assert!(completed.is_empty());

        let completed = reconcile_in_place_keyframe_recoveries(
            &mut armed,
            &mut observed,
            &current,
            &HashSet::from([source]),
        );
        assert!(armed.contains(&source));
        assert!(observed.contains(&source));
        assert!(completed.is_empty());

        let completed = reconcile_in_place_keyframe_recoveries(
            &mut armed,
            &mut observed,
            &current,
            &HashSet::new(),
        );
        assert!(armed.contains(&source));
        assert!(observed.contains(&source));
        assert_eq!(completed, HashSet::from([source]));
        finish_in_place_keyframe_recoveries(&mut armed, &mut observed, &completed);
        assert!(armed.is_empty());
        assert!(observed.is_empty());
    }

    #[test]
    fn unreachable_outer_endpoints_end_media_only_after_repeated_refusals() {
        assert!(!outer_endpoint_unreachable(
            1,
            io::ErrorKind::ConnectionRefused
        ));
        assert!(outer_endpoint_unreachable(
            2,
            io::ErrorKind::ConnectionRefused
        ));
        assert!(outer_endpoint_unreachable(2, io::ErrorKind::NotFound));
        assert!(!outer_endpoint_unreachable(9, io::ErrorKind::WouldBlock));
        assert!(!outer_endpoint_unreachable(9, io::ErrorKind::InvalidData));
    }

    #[test]
    fn projection_retry_escalates_and_stays_bounded() {
        let first = projection_retry_decision(1, io::ErrorKind::InvalidData, true, false);
        assert!(!first.replace_session);
        assert_eq!(first.delay, Duration::from_millis(10));

        let second = projection_retry_decision(2, io::ErrorKind::InvalidData, true, false);
        assert!(second.replace_session);
        assert_eq!(second.delay, Duration::from_millis(20));
        assert!(
            projection_retry_decision(1, io::ErrorKind::InvalidData, true, true).replace_session,
            "a failed replacement fell back into the in-place retry loop"
        );

        for attempt in 1..4 {
            assert!(
                !projection_retry_decision(attempt, io::ErrorKind::WouldBlock, false, false)
                    .replace_session
            );
        }
        assert!(
            projection_retry_decision(4, io::ErrorKind::WouldBlock, false, false).replace_session
        );
        assert_eq!(
            projection_retry_decision(u32::MAX, io::ErrorKind::Other, false, true).delay,
            Duration::from_millis(250),
            "a persistent presenter error can still hot-spin"
        );
    }

    #[cfg(unix)]
    #[test]
    fn frames_reach_the_terminal_inside_a_closed_synchronized_update() {
        #[derive(Clone, Default)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (client, server) = UnixStream::pair().unwrap();
        let client_establish =
            thread::spawn(move || establish(test_transport(client), ChannelKind::Control));
        let _server_side = establish(test_transport(server), ChannelKind::Control).unwrap();
        let (_reader, writer) = client_establish.join().unwrap().unwrap();

        let capture = Capture::default();
        let written = Arc::clone(&capture.0);
        let output: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(capture)));

        let queue = Arc::new((Mutex::new(OutputQueue::default()), Condvar::new()));
        {
            let mut state = queue.0.lock().unwrap();
            state
                .jobs
                .push_back(OutputJob::Control(b"\x1b]2;title\x1b\\".to_vec()));
            state.jobs.push_back(OutputJob::Frame {
                frame_id: 1,
                last: true,
                bytes: b"repaint".to_vec(),
            });
            state.jobs.push_back(OutputJob::Frame {
                frame_id: 2,
                last: true,
                bytes: b"\x1b_Gfirst\x1b\\\x1b_Gsecond\x1b\\placeholders".to_vec(),
            });
            state.stopped = true;
        };
        run_terminal_output(&output, &writer, &queue);

        let bytes = written.lock().unwrap().clone();
        assert_eq!(
            bytes,
            b"\x1b]2;title\x1b\\\x1b[?2026hrepaint\x1b[?2026l\x1b_Gfirst\x1b\\\x1b_Gsecond\x1b\\\x1b[?2026hplaceholders\x1b[?2026l".to_vec(),
            "a repaint is bracketed; unrelated control bytes are not"
        );
        // Any opening bracket the outer terminal sees must be matched, or it stays buffering until
        // its own timeout fires.
        let opens = bytes
            .windows(SYNC_UPDATE_BEGIN.len())
            .filter(|window| *window == SYNC_UPDATE_BEGIN)
            .count();
        let closes = bytes
            .windows(SYNC_UPDATE_END.len())
            .filter(|window| *window == SYNC_UPDATE_END)
            .count();
        assert_eq!(opens, closes);
    }

    #[test]
    fn stopping_output_waits_for_the_terminal_write_before_screen_teardown() {
        struct GatedOutput {
            started: Option<mpsc::SyncSender<()>>,
            release: mpsc::Receiver<()>,
        }
        impl Write for GatedOutput {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Some(started) = self.started.take() {
                    started.send(()).unwrap();
                    self.release.recv().unwrap();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (started, writing) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let output: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(GatedOutput {
                started: Some(started),
                release: released,
            })));
        let writer = crate::ipc::test_shared_writer(Box::new(io::sink()));
        let mut terminal = TerminalOutput::spawn(output, writer).unwrap();
        terminal.enqueue_control(b"upload still being written".to_vec());
        writing.recv_timeout(Duration::from_secs(1)).unwrap();
        let (finished, completion) = mpsc::sync_channel(1);
        let stop = thread::spawn(move || {
            terminal.stop();
            finished.send(()).unwrap();
        });
        assert!(matches!(
            completion.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release.send(()).unwrap();
        completion.recv_timeout(Duration::from_secs(1)).unwrap();
        stop.join().unwrap();
    }

    #[test]
    fn host_graphics_reset_survives_superseding_frames_and_backpressure() {
        let output = TerminalOutput {
            queue: Arc::new((Mutex::new(OutputQueue::default()), Condvar::new())),
            worker: None,
        };
        let mut bytes = crate::host_probe::RESET_GRAPHICS.to_vec();
        bytes.extend_from_slice(b"demoted repaint");
        assert!(output.enqueue_frame(1, true, true, bytes));
        assert!(output.enqueue_frame(2, true, true, b"new repaint".to_vec()));
        assert!(!output.enqueue_frame(3, false, true, vec![0; OUTPUT_QUEUE_BYTES]));
        let state = output.queue.0.lock().unwrap();
        assert_eq!(state.jobs.len(), 1);
        assert!(
            matches!(state.jobs.front(), Some(OutputJob::Control(bytes)) if bytes == crate::host_probe::RESET_GRAPHICS)
        );
        assert_eq!(state.bytes, crate::host_probe::RESET_GRAPHICS.len());
    }

    #[test]
    fn discarding_superseded_frames_keeps_the_queue_accounting_honest() {
        let output = TerminalOutput {
            queue: Arc::new((Mutex::new(OutputQueue::default()), Condvar::new())),
            worker: None,
        };
        output.enqueue_control(b"ctl".to_vec());
        assert!(output.enqueue_frame(1, false, true, b"superseded".to_vec()));
        // A full redraw discards the queued diff, which is now irrelevant, but keeps control bytes.
        assert!(output.enqueue_frame(2, true, true, b"full".to_vec()));

        let state = output.queue.0.lock().unwrap();
        assert_eq!(state.jobs.len(), 2, "the control job survives the discard");
        // The writer subtracts each job's length as it drains, so the running count has to match
        // exactly what is still queued or the effective queue bound drifts upward.
        let queued: usize = state.jobs.iter().map(output_job_len).sum();
        assert_eq!(state.bytes, queued);
        assert_eq!(state.bytes, b"ctl".len() + b"full".len());
    }

    #[test]
    fn render_chunks_are_admitted_as_one_atomic_job() {
        let mut assembler = RenderAssembler::new(32);
        assert!(matches!(
            assembler.push(7, 9, true, false, b"upload".to_vec()),
            RenderAssembly::Pending
        ));
        let RenderAssembly::Complete(frame) =
            assembler.push(7, 9, false, true, b"placeholder".to_vec())
        else {
            panic!("render did not complete");
        };
        assert!(frame.full);
        assert_eq!(frame.bytes, b"uploadplaceholder");
    }

    #[test]
    fn render_assembly_rejects_overflow_and_interleaving() {
        let mut assembler = RenderAssembler::new(4);
        assert!(matches!(
            assembler.push(1, 1, true, false, b"abc".to_vec()),
            RenderAssembly::Pending
        ));
        assert!(matches!(
            assembler.push(1, 1, false, true, b"de".to_vec()),
            RenderAssembly::Rejected
        ));

        assert!(matches!(
            assembler.push(2, 2, false, false, b"a".to_vec()),
            RenderAssembly::Pending
        ));
        assert!(matches!(
            assembler.push(3, 2, false, true, b"b".to_vec()),
            RenderAssembly::Rejected
        ));
    }

    /// A discarded retained body must reach the session as a failed result, or the presenter's
    /// in-flight mark for that source never clears and the source stays blank.
    #[test]
    fn a_discarded_retained_body_reports_failure_once_and_timed_media_does_not() {
        let (sender, receiver) = mpsc::channel();
        let writer = BridgeClientSender::new(move |message| {
            sender.send(message).map_err(|_closed| {
                io::Error::new(io::ErrorKind::BrokenPipe, "test message receiver closed")
            })
        });
        let key = BridgeSourceKey {
            producer: 2,
            context: 1,
            surface: 1,
            track: 4,
        };
        let media = |delivery_id, last| BridgeMedia {
            presentation: 0,
            generation: 24,
            delivery_id,
            source: key,
            record_type: vivid_protocol::messages::RASTER_FRAME,
            offset: 0,
            total: 0,
            last,
            bytes: Vec::new(),
        };

        reject_retained_body(&writer, 9, &media(0, false));
        reject_retained_body(&writer, 9, &media(17, true));
        receiver.try_recv().unwrap_err();

        reject_retained_body(&writer, 9, &media(0, true));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            ClientMessage::BridgeRetainedResult {
                bridge_instance_id: 9,
                source,
                delivered: false,
            } if source == key
        ));
        receiver.try_recv().unwrap_err();
    }

    #[test]
    fn display_reports_precede_input_and_failed_reports_stop_the_batch() {
        let source = BridgeSourceKey {
            producer: 1,
            context: 2,
            surface: 3,
            track: 4,
        };
        let surface = vivid_sdk::presenter::BridgeSurfaceKey {
            producer: source.producer,
            context: source.context,
            surface: source.surface,
        };
        let report = vivid_gateway::PresentationReport {
            correlation: 9,
            source,
            outcome: Some(vivid_protocol::overlay::wire::PresentationOutcome::Presented),
        };
        let (sender, receiver) = mpsc::channel();
        let writer =
            BridgeClientSender::new(move |message| sender.send(message).map_err(io::Error::other));
        forward_overlay_observations(
            &writer,
            8,
            vec![report],
            vec![vivid_gateway::ExternalOverlayInput {
                correlation: 5,
                surface,
                body: vec![1],
            }],
        )
        .unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            ClientMessage::BridgePresentation { correlation: 9, .. }
        ));
        assert!(
            matches!(receiver.try_recv().unwrap(),ClientMessage::OverlayInput { surface:key, body, .. } if key==surface && body==[1])
        );
        let failed = BridgeClientSender::new(|message| {
            assert!(
                matches!(message, ClientMessage::BridgePresentation { .. }),
                "input overtook failed presentation publication"
            );
            Err(io::ErrorKind::BrokenPipe.into())
        });
        assert_eq!(
            forward_overlay_observations(
                &failed,
                8,
                vec![report],
                vec![vivid_gateway::ExternalOverlayInput {
                    correlation: 5,
                    surface,
                    body: vec![1]
                }]
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn correlated_chunks_keep_peer_service_and_front_retry_order() {
        let a = BridgeSourceKey {
            producer: 1,
            context: 1,
            surface: 1,
            track: 1,
        };
        let b = BridgeSourceKey { producer: 2, ..a };
        let chunk = |source, presentation, offset| BridgeMedia {
            presentation,
            generation: 1,
            delivery_id: presentation,
            source,
            record_type: vivid_protocol::messages::VECTOR_FRAME,
            offset,
            total: 3,
            last: offset == 2,
            bytes: vec![0],
        };
        let mut queues = TrackMediaQueues::default();
        assert!(queues.push(chunk(a, 1, 0), 3).is_ok());
        assert!(queues.push(chunk(a, 1, 1), 3).is_ok());
        assert!(queues.push(chunk(b, 2, 0), 3).is_ok());
        let peer = queues.pop_media_where(|media| media.source != a).unwrap();
        assert_eq!(peer.source, b);
        let first = queues.pop().unwrap();
        assert_eq!(first.offset, 0);
        assert!(queues.retry_front(first, 3).is_ok());
        assert_eq!(queues.pop().unwrap().offset, 0);
        assert_eq!(queues.pop().unwrap().offset, 1);
        assert_eq!((queues.bytes, queues.chunks), (0, 0));
        let (sender, receiver) = mpsc::channel();
        let writer =
            BridgeClientSender::new(move |message| sender.send(message).map_err(io::Error::other));
        reject_retained_body(&writer, 9, &peer);
        assert!(
            matches!(receiver.try_recv().unwrap(),ClientMessage::BridgePresentation {bridge_instance_id:9, correlation:2, source, outcome:None} if source==b)
        );
        assert!(
            receiver.try_recv().is_err(),
            "display abandonment must not fabricate a write ACK"
        );
    }

    fn test_surface(key: BridgeSourceKey) -> BridgeSurface {
        BridgeSurface {
            key: vivid_sdk::presenter::BridgeSurfaceKey {
                producer: key.producer,
                context: key.context,
                surface: key.surface,
            },
            overlay_window: None,
            overlay_layouts: Vec::new(),
            logical_width: 16,
            logical_height: 16,
            capture_policy: 0,
            descriptor: vivid_sdk::presenter::BridgeSourceDescriptor {
                role: 1,
                title: "test surface".into(),
                content_revision: 1,
                semantic_availability: 0,
                locator: String::new(),
            },
        }
    }

    #[test]
    fn presenter_cell_size_survives_terminal_grid_polling() {
        let presenter = vivid_sdk::presenter::DisplayMetrics {
            columns: 120,
            rows: 42,
            cell_width: 10,
            cell_height: 25,
        };
        let mut terminal_resize = vivid_sdk::presenter::DisplayMetrics {
            columns: 121,
            rows: 43,
            cell_width: 9,
            cell_height: 24,
        };

        apply_cell_size(&mut terminal_resize, pack_cell_size(presenter));

        assert_eq!((terminal_resize.columns, terminal_resize.rows), (121, 43));
        assert_eq!(
            (terminal_resize.cell_width, terminal_resize.cell_height),
            (10, 25),
            "the TTY supplies the live grid, but nested raster pixels must use presenter cells"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_attachment_returns_the_server_diagnostic_before_terminal_entry() {
        let (client_stream, server_stream) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let (mut reader, writer) =
                establish(test_transport(server_stream), ChannelKind::Control).unwrap();
            assert!(matches!(
                reader.recv::<ClientMessage>().unwrap(),
                ClientMessage::Attach { replace: false, .. }
            ));
            crate::ipc::send(
                &writer,
                &ServerMessage::Error("session already has an attached client".into()),
            )
            .unwrap();
        });
        let (mut reader, writer) =
            establish(test_transport(client_stream), ChannelKind::Control).unwrap();

        let error = request_attachment(
            &mut reader,
            &writer,
            JoinOptions::default(),
            crate::ipc::AttachmentTarget::Session,
            vivid_sdk::presenter::DisplayMetrics {
                columns: 80,
                rows: 24,
                cell_width: 10,
                cell_height: 20,
            },
            true,
            false,
            None,
        )
        .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(error.to_string(), "session already has an attached client");
        server.join().unwrap();
    }

    #[test]
    fn clipboard_message_is_mirrored_as_exact_utf8_osc52_control_bytes() {
        assert_eq!(
            clipboard_control_sequence("héllo 🦀"),
            b"\x1b]52;c;aMOpbGxvIPCfpoA=\x1b\\"
        );
    }

    #[cfg(unix)]
    fn test_transport(stream: UnixStream) -> crate::platform::Transport {
        let reader = stream.try_clone().unwrap();
        let timeout_stream = stream.try_clone().unwrap();
        crate::platform::Transport::new(
            Box::new(reader),
            Box::new(stream),
            crate::platform::ConnectionCancel::inert(),
            Arc::new(move |duration| timeout_stream.set_read_timeout(duration)),
        )
    }

    fn receive_bridge_message_until(
        receiver: &mpsc::Receiver<ClientMessage>,
        seen: &mut Vec<ClientMessage>,
        description: &str,
        predicate: impl Fn(&ClientMessage) -> bool,
    ) -> usize {
        loop {
            let message = receiver
                .recv_timeout(Duration::from_secs(2))
                .unwrap_or_else(|error| {
                    panic!("timed out waiting for {description}: {error}; messages={seen:#?}")
                });
            seen.push(message);
            let index = seen.len() - 1;
            if predicate(&seen[index]) {
                return index;
            }
        }
    }

    fn project_outer_timed_sources(
        presenter: &crate::media::VirtualVivid,
        expected_sources: usize,
    ) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            if snapshot.sources.len() == expected_sources {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "outer test presenter never created {expected_sources} timed sources"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn prefix_parser_sends_literal_and_actions() {
        let mut parser = PrefixParser::default();
        let commands = parser.feed(b"a\x02\x02\x02%z");
        assert!(matches!(&commands[0], ParsedInput::Input(bytes) if bytes == b"a"));
        assert!(matches!(&commands[1], ParsedInput::Input(bytes) if bytes == b"\x02"));
        assert!(matches!(
            commands[2],
            ParsedInput::Action(Action::Split(Axis::Horizontal))
        ));
        assert!(matches!(&commands[3], ParsedInput::Input(bytes) if bytes == b"z"));
    }

    #[test]
    fn live_raster_hydrates_a_new_outer_source() {
        assert!(hydrates_retained_source(
            vivid_protocol::messages::RASTER_FRAME
        ));
        assert!(hydrates_retained_source(
            vivid_protocol::messages::IMAGE_DATA
        ));
        assert!(!hydrates_retained_source(
            vivid_protocol::messages::VIDEO_PACKET
        ));
    }

    #[test]
    fn recreated_playing_video_trace_orders_decoder_recreation_before_play() {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&messages);
        let sender = BridgeClientSender::new(move |message| {
            captured.lock().unwrap().push(message);
            Ok(())
        });
        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let source = BridgeSource {
            decoder_reset_serial: 1,
            key,
            kind: BridgeSourceKind::Video {
                codec_string: None,
                decoder_config: None,
                codec: "h264".into(),
                packetization: "h264-annexb-au-v1".into(),
                extradata: Vec::new(),
                width: 16,
                height: 16,
                profile: 0,
                level: 0,
                bitrate: 0,
                color_primaries: 1,
                transfer: 1,
                matrix: 1,
                range: 1,
                sar_num: 1,
                sar_den: 1,
                max_access_unit_bytes: 1024,
            },
            live: false,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: true,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 8_033_333,
                minimum_buffer_us: 33_000,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };

        trace_projection_change(
            &sender,
            19,
            Instant::now(),
            ProjectionChange::Sources,
            &[],
            std::slice::from_ref(&source),
            &HashSet::from([key]),
            &[(key, 2)],
        );

        let messages = messages.lock().unwrap();
        assert!(matches!(
            &messages[0],
            ClientMessage::BridgeTrace {
                bridge_instance_id: 19,
                event: BridgeMediaTraceEvent {
                    source: Some(source),
                    kind: MediaTraceKind::OuterTrackRecreated {
                        attachment_generation: 2,
                        playing: true,
                    },
                    ..
                },
            } if *source == key
        ));
        assert!(matches!(
            &messages[1],
            ClientMessage::BridgeTrace {
                event: BridgeMediaTraceEvent {
                    source: Some(source),
                    kind: MediaTraceKind::PlaybackControl {
                        control: MediaPlaybackControl::Play,
                        request: Some(request),
                    },
                    ..
                },
                ..
            } if *source == key && request.start_pts_us == 8_033_333
        ));
    }

    #[test]
    fn prefix_arrow_can_span_reads() {
        let mut parser = PrefixParser::default();
        assert!(parser.feed(b"\x02\x1b[").is_empty());
        assert!(matches!(
            parser.feed(b"A").as_slice(),
            [ParsedInput::Action(Action::Focus(Direction::Up))]
        ));
    }

    #[test]
    fn sgr_mouse_is_decoded_without_forwarding_outer_coordinates_as_text() {
        let mut parser = PrefixParser::default();
        let commands = parser.feed(b"\x1b[<68;12;7M");
        assert!(matches!(
            commands.as_slice(),
            [ParsedInput::Mouse(
                MouseEvent {
                    button: 0,
                    x: 11,
                    y: 6,
                    kind: MouseKind::Wheel,
                    shift: true,
                    alt: false,
                    ctrl: false,
                },
                MouseCoordinates::Cells
            )]
        ));
    }

    #[test]
    fn configured_prefix_binding_overrides_default_key() {
        let bindings = std::collections::BTreeMap::from([
            ("f".to_owned(), "split-horizontal".to_owned()),
            ("h".to_owned(), "new-tab".to_owned()),
        ]);
        let mut parser = PrefixParser::new(0x01, &bindings);
        assert!(matches!(
            parser.feed(b"\x01f").as_slice(),
            [ParsedInput::Action(Action::Split(Axis::Horizontal))]
        ));
        assert_eq!(
            parser.feed(b"\x01h"),
            [ParsedInput::Action(Action::NewTab)],
            "configured bindings override tmux-compatible defaults"
        );
    }

    #[test]
    fn floating_default_keys_are_case_sensitive() {
        let mut parser = PrefixParser::default();
        for (byte, action) in [
            (b"\x02f".as_slice(), Action::NewFloatingPane),
            (b"\x02F", Action::ToggleFloatingPanes),
            (b"\x02P", Action::TogglePanePinned),
            (b"\x02m", Action::EnterFloatingMoveMode),
            (b"\x02r", Action::EnterFloatingResizeMode),
            (b"\x02a", Action::ToggleAgentNavigator),
            (b"\x02w", Action::ToggleTabNavigator),
            (b"\x02i", Action::ShowPaneSummary),
            (b"\x02,", Action::BeginRenameTab),
            (b"\x02<", Action::MoveTabPrevious),
            (b"\x02>", Action::MoveTabNext),
            (b"\x02T", Action::CycleTabView),
        ] {
            let commands = parser.feed(byte);
            assert_eq!(commands.len(), 1, "one action per chord");
            assert!(matches!(&commands[0], ParsedInput::Action(parsed) if *parsed == action));
        }
        assert!(
            matches!(
                parser.feed(b"\x02p").as_slice(),
                [ParsedInput::Action(Action::PreviousTab)]
            ),
            "lowercase p keeps its previous-tab meaning"
        );
        for name in [
            "new-floating-pane",
            "toggle-floating-panes",
            "toggle-pane-pinned",
            "enter-floating-move-mode",
            "enter-floating-resize-mode",
            "agent-navigator",
            "tab-navigator",
            "rename-tab",
            "confirm-close-pane",
        ] {
            assert!(parse_configured_action(name).is_some());
        }
    }

    #[test]
    fn float_edit_scanner_is_fragment_safe_and_preserves_non_edit_input() {
        let mut scanner = FloatEditScanner::default();
        let (commands, forward) = scanner.scan(b"x\x1b[");
        assert!(commands.is_empty());
        assert_eq!(forward, b"x");

        let (commands, forward) = scanner.scan(b"A\x1b[1;");
        assert_eq!(
            commands,
            [FloatingEditCommand::Step {
                direction: Direction::Up,
                cells: 1,
            }]
        );
        assert!(forward.is_empty());
        let (commands, forward) = scanner.scan(b"2D!");
        assert_eq!(
            commands,
            [FloatingEditCommand::Step {
                direction: Direction::Left,
                cells: 5,
            }]
        );
        assert_eq!(forward, b"!");

        let (commands, forward) = scanner.scan(b"\rtrailing");
        assert_eq!(commands, [FloatingEditCommand::Commit]);
        assert_eq!(forward, b"trailing");
    }

    #[test]
    fn float_edit_scanner_expires_only_a_bare_escape() {
        let mut scanner = FloatEditScanner::default();
        assert!(scanner.scan(b"\x1b").0.is_empty());
        assert_eq!(
            scanner.expire(Instant::now() + client_input::ESCAPE_DELAY),
            Some(FloatingEditCommand::Cancel)
        );

        assert!(scanner.scan(b"\x1b[").0.is_empty());
        assert_eq!(
            scanner.expire(Instant::now() + Duration::from_secs(1)),
            None,
            "a fragmented arrow prefix must not become Escape"
        );
        assert_eq!(scanner.reset(), b"\x1b[");
    }

    /// A terminal that has stopped draining must not stall the thread that dispatches Vivid
    /// media. This is the failure that made a hidden tab's image stick and video freeze while the
    /// outer terminal was behind: both travel through the same reader thread.
    #[test]
    fn a_stalled_terminal_does_not_block_frame_enqueue() {
        /// A terminal whose writes never complete until released.
        struct StalledTerminal(Arc<(Mutex<bool>, Condvar)>);

        impl Write for StalledTerminal {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let (lock, signal) = &*self.0;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = signal.wait(released).unwrap();
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let output: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(StalledTerminal(Arc::clone(&gate)))));
        let writer = crate::ipc::test_shared_writer(Box::new(io::sink()));
        let mut terminal = TerminalOutput::spawn(output, writer).unwrap();

        // The writer thread is parked inside the first frame's write.
        assert!(terminal.enqueue_frame(1, true, true, vec![b'a'; 16]));
        let start = Instant::now();
        for frame in 2..64_u64 {
            assert!(
                terminal.enqueue_frame(frame, false, true, vec![b'b'; 16]),
                "queueing must not depend on the terminal draining"
            );
        }
        terminal.enqueue_control(b"\x07".to_vec());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "enqueue blocked on the stalled terminal"
        );

        // Past the byte bound the backlog is discarded and the caller is told to resynchronize,
        // because an incremental diff can never be dropped on its own.
        assert!(!terminal.enqueue_frame(64, false, true, vec![0; OUTPUT_QUEUE_BYTES + 1]));

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        terminal.stop();
    }

    #[test]
    fn full_bridge_media_queue_drops_instead_of_blocking_input() {
        let (media_wakeup, receiver) = mpsc::sync_channel(1);
        let dropped = Arc::new(Mutex::new(HashSet::new()));
        let queue_drops = Arc::new(AtomicU64::new(0));
        let mut worker = BridgeWorker {
            admitted_sources: [7, 8]
                .into_iter()
                .map(|track| BridgeSourceKey {
                    producer: 3,
                    context: 1,
                    surface: 7,
                    track,
                })
                .collect(),
            cancel: Arc::new(|| {}),
            release_bridge: Arc::new(|| {}),
            media: Arc::new(Mutex::new(TrackMediaQueues::default())),
            media_wakeup: Some(media_wakeup),
            queue_records_per_track: 1,
            snapshot: Arc::new(Mutex::new(None)),
            dropped: Arc::clone(&dropped),
            generation: 1,
            queue_drops: Arc::clone(&queue_drops),
            stopped: Arc::new(AtomicBool::new(false)),
            thread: None,
        };
        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let record = || BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 11,
            source: key,
            record_type: vivid_protocol::messages::VIDEO_PACKET,
            offset: 0,
            total: 1,
            last: true,
            bytes: vec![0],
        };

        assert!(worker.queue_media(record()));
        assert!(!worker.queue_media(record()));
        let audio_key = BridgeSourceKey { track: 8, ..key };
        assert!(
            worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 12,
                source: audio_key,
                record_type: vivid_protocol::messages::AUDIO_PACKET,
                offset: 0,
                total: 1,
                last: true,
                bytes: vec![0],
            }),
            "a full video-track queue must not consume the audio track's bounded queue"
        );
        assert!(
            dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .contains(&11)
        );
        receiver.try_recv().unwrap();
        assert_eq!(
            worker
                .media
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop()
                .unwrap()
                .generation,
            1
        );
        // The drop is counted for `inspect-media` without changing the drop behavior itself.
        assert_eq!(queue_drops.load(Ordering::Relaxed), 1);
    }

    /// The outer terminal resizes while the nested session is live. The bridge names the target
    /// generation on every scene commit, so it has to follow the outer target: a bridge that never
    /// reads the announcement has every later commit rejected, and the recovery for that is
    /// replacing the whole outer session instead of moving one node.
    ///
    /// The commit here deliberately runs before the announcement is read, which is what a resize
    /// landing mid-transaction looks like, so the recovery is the one under test.
    #[test]
    #[cfg(unix)]
    fn a_scene_commit_that_crosses_an_outer_resize_stays_in_the_same_outer_session() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-resize.sock");
        let presenter = match VirtualVivid::start(socket.clone(), MediaConfig::default()) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping outer resize bridge socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let mut bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let surface = test_surface(key);
        let node = |width: i64| BridgeNode {
            producer: key.producer,
            node: 1,
            fragment: 0,
            surface: surface.key,
            x: 0,
            y: 0,
            width,
            height: 1_i64 << 32,
            z_index: 0,
            visible: true,
            clip: vivid_sdk::presenter::BridgeClipRect {
                x: 0,
                y: 0,
                width,
                height: 1_i64 << 32,
            },
        };
        bridge
            .rebuild(std::slice::from_ref(&surface), &[], &[node(2_i64 << 32)])
            .expect("initial projection");

        for (index, (columns, rows)) in [(100_u16, 30_u16), (64, 18)].into_iter().enumerate() {
            presenter.update_metrics(7, columns, rows, (10, 20));

            let width = (4 + index as i64) << 32;
            bridge.update_nodes(&[node(width)]).unwrap_or_else(|error| {
                panic!("a node move across outer resize {index} left the outer session: {error}")
            });
        }
    }

    /// A target announcement a nested producer cannot apply is worse than none: it is discarded,
    /// and the producer keeps naming the target it read at `WELCOME` for the rest of the session.
    #[test]
    #[cfg(unix)]
    fn an_outer_target_announcement_is_one_a_nested_producer_can_apply() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-announce.sock");
        let presenter = match VirtualVivid::start(socket.clone(), MediaConfig::default()) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping outer announcement socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let mut bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        presenter.update_metrics(7, 100, 30, (10, 20));

        let followed = (0..200).any(|_| {
            let moved = bridge.poll_outer_session();
            if !moved {
                thread::sleep(Duration::from_millis(5));
            }
            moved
        });
        assert!(
            followed,
            "the bridge could not apply the outer target announcement"
        );
    }

    #[test]
    #[cfg(unix)]
    fn bridge_applies_outer_target_changes_before_the_next_scene_commit() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-resize.sock");
        let presenter = match VirtualVivid::start(socket.clone(), MediaConfig::default()) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping outer resize socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        presenter.update_metrics(7, 80, 22, (10, 20));
        let secret = presenter.issue_pane_capability(7).unwrap();
        let mut bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&secret).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        presenter.update_metrics(7, 120, 40, (9, 18));
        let deadline = Instant::now() + Duration::from_secs(1);
        let resized = loop {
            if let Some(display) = bridge.service_session_events().unwrap() {
                break display;
            }
            assert!(
                Instant::now() < deadline,
                "outer TARGET_CHANGED was not applied"
            );
            thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(
            resized,
            DisplayMetrics {
                columns: 120,
                rows: 40,
                cell_width: 9,
                cell_height: 18,
            }
        );
        assert_eq!(bridge.display_metrics(), resized);
    }

    #[test]
    #[cfg(unix)]
    fn bridge_delivers_consecutive_raster_frames_to_one_outer_source() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-raster.sock");
        let presenter = match VirtualVivid::start(socket.clone(), MediaConfig::default()) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping bridge raster socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let client_establish = thread::spawn(move || {
            crate::ipc::establish(test_transport(client), ChannelKind::Control)
        });
        let (mut server_reader, _server_writer) =
            establish(test_transport(server), ChannelKind::Control).unwrap();
        let (_client_reader, client_writer) = client_establish.join().unwrap().unwrap();
        let presenter_cell_size =
            Arc::new(AtomicU32::new(pack_cell_size(bridge.display_metrics())));
        let mut worker =
            BridgeWorker::spawn(bridge, client_writer, 8, presenter_cell_size).unwrap();
        let (ack_sender, ack_receiver) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(message) = server_reader.recv::<ClientMessage>() {
                if let ClientMessage::BridgeMediaAck {
                    delivery_id,
                    delivered,
                } = message
                {
                    let _ = ack_sender.send((delivery_id, delivered));
                }
            }
        });

        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let source = BridgeSource {
            decoder_reset_serial: 1,
            key,
            kind: BridgeSourceKind::Raster {
                width: 2,
                height: 1,
                alpha_mode: 1,
                compression_mode: 1,
                delta_operation_limit: None,
            },
            live: true,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 0,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        let node = BridgeNode {
            producer: key.producer,
            node: 1,
            fragment: 0,
            surface: test_surface(key).key,
            x: 0,
            y: 0,
            width: 2_i64 << 32,
            height: 1_i64 << 32,
            z_index: 0,
            visible: true,
            clip: vivid_sdk::presenter::BridgeClipRect {
                x: 0,
                y: 0,
                width: 2_i64 << 32,
                height: 1_i64 << 32,
            },
        };
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 1,
            surfaces: vec![test_surface(key)],
            tracks: vec![source],
            nodes: vec![node],
            videos_needing_keyframes: Vec::new(),
        });

        let frames = [
            media::raster_frame_body(&vivid_protocol::media::RasterFrame {
                epoch: 1,
                frame_id: 1,
                width: 2,
                height: 1,
                rgba: &[255, 0, 0, 255, 0, 0, 0, 255],
            })
            .unwrap(),
            media::raster_frame_body(&vivid_protocol::media::RasterFrame {
                epoch: 1,
                frame_id: 2,
                width: 2,
                height: 1,
                rgba: &[0, 255, 0, 255, 0, 0, 0, 255],
            })
            .unwrap(),
        ];
        for (index, frame) in frames.iter().enumerate() {
            let delivery_id = 41 + index as u64;
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id,
                source: key,
                record_type: vivid_protocol::messages::RASTER_FRAME,
                offset: 0,
                total: frame.len() as u32,
                last: true,
                bytes: frame.clone(),
            }));
            assert_eq!(
                ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
                (delivery_id, true)
            );
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
                if snapshot
                    .sources
                    .first()
                    .and_then(|source| source.retained_raster.as_ref())
                    .is_some_and(|raster| raster.frame_id == 1 + index as u64)
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "outer raster frame was not updated"
                );
                thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn recreated_raster_track_accepts_retained_canvas_after_tab_return() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-raster-tab-return.sock");
        let presenter = match VirtualVivid::start(socket, MediaConfig::default()) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping raster tab-return socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(presenter.endpoint())
        .build()
        .unwrap();
        let (message_sender, message_receiver) = mpsc::channel();
        let mut worker = BridgeWorker::spawn_with_sender(
            bridge,
            BridgeClientSender::new(move |message| {
                message_sender.send(message).map_err(|_closed| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "test message receiver closed")
                })
            }),
            8,
        )
        .unwrap();
        let mut seen = Vec::new();
        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let source = BridgeSource {
            decoder_reset_serial: 1,
            key,
            kind: BridgeSourceKind::Raster {
                width: 2,
                height: 1,
                alpha_mode: 1,
                compression_mode: 1,
                delta_operation_limit: Some(8),
            },
            live: true,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 0,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        let node = BridgeNode {
            producer: key.producer,
            node: 1,
            fragment: 0,
            surface: test_surface(key).key,
            x: 0,
            y: 0,
            width: 2_i64 << 32,
            height: 1_i64 << 32,
            z_index: 0,
            visible: true,
            clip: vivid_sdk::presenter::BridgeClipRect {
                x: 0,
                y: 0,
                width: 2_i64 << 32,
                height: 1_i64 << 32,
            },
        };
        let visible_snapshot = |virtual_revision| BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision,
            surfaces: vec![test_surface(key)],
            tracks: vec![source.clone()],
            nodes: vec![node.clone()],
            videos_needing_keyframes: Vec::new(),
        };

        worker.replace_snapshot(visible_snapshot(1));
        let initial_applied = receive_bridge_message_until(
            &message_receiver,
            &mut seen,
            "initial raster tab projection",
            |message| {
                matches!(
                    message,
                    ClientMessage::BridgeApplied {
                        virtual_revision: 1,
                        ..
                    }
                )
            },
        );
        assert!(matches!(
            &seen[initial_applied],
            ClientMessage::BridgeApplied {
                recreated_retained_sources,
                ..
            } if recreated_retained_sources == std::slice::from_ref(&key)
        ));
        let pixels = [0x10, 0x20, 0x30, 0xff, 0x40, 0x50, 0x60, 0xff];
        let canvas = media::raster_frame_body(&vivid_protocol::media::RasterFrame {
            epoch: 1,
            frame_id: 9,
            width: 2,
            height: 1,
            rgba: &pixels,
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 41,
            source: key,
            record_type: vivid_protocol::messages::RASTER_FRAME,
            offset: 0,
            total: u32::try_from(canvas.len()).unwrap(),
            last: true,
            bytes: canvas.clone(),
        }));
        receive_bridge_message_until(
            &message_receiver,
            &mut seen,
            "initial raster canvas delivery",
            |message| {
                matches!(
                    message,
                    ClientMessage::BridgeMediaAck {
                        delivery_id: 41,
                        delivered: true
                    }
                )
            },
        );
        assert!(presenter.wait_for_retained_media(7, Duration::from_secs(2)));

        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 2,
            surfaces: Vec::new(),
            tracks: Vec::new(),
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        receive_bridge_message_until(
            &message_receiver,
            &mut seen,
            "hidden raster tab projection",
            |message| {
                matches!(
                    message,
                    ClientMessage::BridgeApplied {
                        virtual_revision: 2,
                        ..
                    }
                )
            },
        );

        worker.replace_snapshot(visible_snapshot(3));
        let restored_applied = receive_bridge_message_until(
            &message_receiver,
            &mut seen,
            "restored raster tab projection",
            |message| {
                matches!(
                    message,
                    ClientMessage::BridgeApplied {
                        virtual_revision: 3,
                        ..
                    }
                )
            },
        );
        assert!(matches!(
            &seen[restored_applied],
            ClientMessage::BridgeApplied {
                recreated_retained_sources,
                ..
            } if recreated_retained_sources == std::slice::from_ref(&key)
        ));
        let blank = presenter.projection_snapshot(&HashSet::from([7]));
        assert_eq!(blank.sources.len(), 1);
        assert!(blank.sources[0].retained_raster.is_none());

        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 0,
            source: key,
            record_type: vivid_protocol::messages::RASTER_FRAME,
            offset: 0,
            total: u32::try_from(canvas.len()).unwrap(),
            last: true,
            bytes: canvas,
        }));
        receive_bridge_message_until(
            &message_receiver,
            &mut seen,
            "retained canvas hydration after tab return",
            |message| {
                matches!(
                    message,
                    ClientMessage::BridgeRetainedResult { source, .. } if *source == key
                )
            },
        );
        let restored = presenter.projection_snapshot(&HashSet::from([7]));
        let retained = restored.sources[0]
            .retained_raster
            .as_ref()
            .expect("restored raster track remained blank");
        assert_eq!(&*retained.pixels, pixels);
    }

    /// A page-sized raster relay: geometry, compression, and one page turn's worth of pixels.
    #[cfg(unix)]
    const PAGE_WIDTH: u32 = 256;
    #[cfg(unix)]
    const PAGE_HEIGHT: u32 = 64;
    #[cfg(unix)]
    const PAGE_DELTA_OPERATIONS: u32 = 8;

    /// A document page: a light background with a few dark bands, like rendered text.
    #[cfg(unix)]
    fn page_pixels(shade: u8) -> Vec<u8> {
        let mut pixels = vec![0xf5_u8; (PAGE_WIDTH * PAGE_HEIGHT * 4) as usize];
        for (index, byte) in pixels.iter_mut().enumerate() {
            let row = index as u32 / (PAGE_WIDTH * 4);
            if index % 4 == 3 {
                *byte = 0xff;
            } else if row % 8 < 2 {
                *byte = shade;
            }
        }
        pixels
    }

    #[cfg(unix)]
    fn page_frame_body(frame_id: u64, shade: u8) -> Vec<u8> {
        media::raster_frame_body(&vivid_protocol::media::RasterFrame {
            epoch: 1,
            frame_id,
            width: PAGE_WIDTH,
            height: PAGE_HEIGHT,
            rgba: &page_pixels(shade),
        })
        .unwrap()
    }

    #[cfg(unix)]
    fn page_source(key: BridgeSourceKey) -> BridgeSource {
        BridgeSource {
            decoder_reset_serial: 1,
            key,
            kind: BridgeSourceKind::Raster {
                width: PAGE_WIDTH,
                height: PAGE_HEIGHT,
                alpha_mode: 1,
                compression_mode: 1,
                delta_operation_limit: Some(PAGE_DELTA_OPERATIONS),
            },
            live: true,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 0,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        }
    }

    #[cfg(unix)]
    fn page_node(key: BridgeSourceKey) -> BridgeNode {
        BridgeNode {
            producer: key.producer,
            node: 1,
            fragment: 0,
            surface: test_surface(key).key,
            x: 0,
            y: 0,
            width: 8_i64 << 32,
            height: 4_i64 << 32,
            z_index: 0,
            visible: true,
            clip: vivid_sdk::presenter::BridgeClipRect {
                x: 0,
                y: 0,
                width: 8_i64 << 32,
                height: 4_i64 << 32,
            },
        }
    }

    /// The outer track mirrors the nested track's compression, so the relay has to use it.
    ///
    /// A nested document reader compresses its page turns, and a rendered page compresses by more
    /// than an order of magnitude. Relaying the decoded pixels raw put a whole framebuffer on the
    /// outer connection for every page turn: free over a local socket, and the dominant cost over
    /// a forwarded one, which is where nested reading actually got slow. Scrolling and panning
    /// send deltas rather than page turns, so both forms are covered here.
    #[test]
    #[cfg(unix)]
    fn a_relayed_raster_page_keeps_its_compression_on_the_outer_link() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-page.sock");
        let (outer_media_sender, outer_media_receiver) = mpsc::sync_channel(8);
        let presenter = match VirtualVivid::start_with_events(
            socket.clone(),
            MediaConfig::default(),
            Some(outer_media_sender),
        ) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping relayed raster compression socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let client_establish = thread::spawn(move || {
            crate::ipc::establish(test_transport(client), ChannelKind::Control)
        });
        let (_server_reader, _server_writer) =
            establish(test_transport(server), ChannelKind::Control).unwrap();
        let (_client_reader, client_writer) = client_establish.join().unwrap().unwrap();
        let presenter_cell_size =
            Arc::new(AtomicU32::new(pack_cell_size(bridge.display_metrics())));
        let mut worker =
            BridgeWorker::spawn(bridge, client_writer, 8, presenter_cell_size).unwrap();

        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 1,
            surfaces: vec![test_surface(key)],
            tracks: vec![page_source(key)],
            nodes: vec![page_node(key)],
            videos_needing_keyframes: Vec::new(),
        });

        // The nested producer's own frame is uncompressed here on purpose: the outer hop owes the
        // link its compression regardless of the form the inner hop happened to use.
        let frame = page_frame_body(1, 0x10);
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 41,
            source: key,
            record_type: vivid_protocol::messages::RASTER_FRAME,
            offset: 0,
            total: frame.len() as u32,
            last: true,
            bytes: frame.clone(),
        }));

        let page = outer_media_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the outer presenter never received the relayed page");
        let relayed = page.body;
        let flags = u32::from_be_bytes(relayed[4..8].try_into().unwrap());
        assert_ne!(
            flags & media::RASTER_FRAME_ZSTD,
            0,
            "a relayed page must not reach the outer link as raw pixels"
        );
        assert!(
            relayed.len() * 4 < frame.len(),
            "the relayed page is {} bytes against a {} byte framebuffer, so it was not compressed \
             in any useful sense",
            relayed.len(),
            frame.len()
        );
        // The outer presenter validates every raster body it accepts by decoding it, so a body it
        // took is already legible; check that the compressed relay kept the pixels too.
        let decoded = media::decode_raster_pixels(
            media::parse_full_raster_frame(&relayed).expect("relayed page parses"),
        )
        .expect("relayed page decodes");
        assert_eq!(decoded, page_pixels(0x10), "the relayed page lost pixels");
        presenter.complete_bridge_delivery(page.delivery_id, true);

        // The same obligation on a scroll: a delta large enough to be worth compressing is one the
        // outer link must not carry raw either.
        let band = vec![0x40_u8; (PAGE_WIDTH * PAGE_HEIGHT / 2 * 4) as usize];
        let delta = media::raster_delta_frame_body(
            &vivid_protocol::media::RasterDeltaFrame {
                epoch: 1,
                frame_id: 2,
                base_frame_id: 1,
                pts_us: 0,
                duration_us: 0,
                width: PAGE_WIDTH,
                height: PAGE_HEIGHT,
                operations: &[media::RasterDeltaOperation::Overwrite {
                    x: 0,
                    y: 0,
                    width: PAGE_WIDTH,
                    height: PAGE_HEIGHT / 2,
                    rgba: &band,
                }],
            },
            PAGE_DELTA_OPERATIONS,
            false,
        )
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 42,
            source: key,
            record_type: vivid_protocol::messages::RASTER_FRAME,
            offset: 0,
            total: delta.len() as u32,
            last: true,
            bytes: delta.clone(),
        }));

        let relayed = outer_media_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("the outer presenter never received the relayed delta")
            .body;
        let flags = u32::from_be_bytes(relayed[4..8].try_into().unwrap());
        assert_ne!(
            flags & media::RASTER_FRAME_DELTA,
            0,
            "the delta became a full frame"
        );
        assert_ne!(
            flags & media::RASTER_FRAME_ZSTD,
            0,
            "a relayed delta must not reach the outer link as raw pixels"
        );
        assert!(
            relayed.len() * 4 < delta.len(),
            "the relayed delta is {} bytes against a {} byte delta, so it was not compressed in \
             any useful sense",
            relayed.len(),
            delta.len()
        );
    }

    #[test]
    #[cfg(unix)]
    fn bridge_forwards_linked_preroll_and_applies_play_before_video() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("outer-vivid.sock");
        let (outer_media_sender, outer_media_receiver) = mpsc::sync_channel(8);
        let presenter = match VirtualVivid::start_with_events(
            socket.clone(),
            MediaConfig::default(),
            Some(outer_media_sender),
        ) {
            Ok(presenter) => presenter,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping bridge pre-roll socket test: {error}");
                return;
            }
            Err(error) => panic!("virtual outer presenter start failed: {error}"),
        };
        let token = presenter.issue_pane_capability(7).unwrap();
        presenter.update_metrics(7, 80, 22, (10, 20));
        let bridge = vivid_gateway::OuterBridge::builder(
            Secret32::from_hex(&token).unwrap(),
            DisplayMetrics::default(),
        )
        .control_endpoint(format!("unix:{}", socket.display()))
        .build()
        .unwrap();

        let (client, server) = UnixStream::pair().unwrap();
        let client_establish = thread::spawn(move || {
            crate::ipc::establish(test_transport(client), ChannelKind::Control)
        });
        let (mut server_reader, _server_writer) =
            establish(test_transport(server), ChannelKind::Control).unwrap();
        let (_client_reader, client_writer) = client_establish.join().unwrap().unwrap();
        let presenter_cell_size =
            Arc::new(AtomicU32::new(pack_cell_size(bridge.display_metrics())));
        let mut worker =
            BridgeWorker::spawn(bridge, client_writer, 8, presenter_cell_size).unwrap();

        let key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let video_key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 8,
        };
        let video_source = BridgeSource {
            decoder_reset_serial: 1,
            key: video_key,
            kind: BridgeSourceKind::Video {
                codec_string: None,
                decoder_config: None,
                codec: "h264".into(),
                packetization: "h264-annexb-au-v1".into(),
                extradata: Vec::new(),
                width: 16,
                height: 16,
                profile: 0,
                level: 0,
                bitrate: 0,
                color_primaries: 1,
                transfer: 1,
                matrix: 1,
                range: 1,
                sar_num: 1,
                sar_den: 1,
                max_access_unit_bytes: 1024,
            },
            live: false,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 100_000,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        let audio_source = BridgeSource {
            decoder_reset_serial: 1,
            key,
            kind: BridgeSourceKind::Audio {
                codec_string: None,
                linked_video: Some(video_key),
                codec: "pcm_s16le".into(),
                packetization: "pcm-packet-v1".into(),
                extradata: Vec::new(),
                sample_rate: 48_000,
                channels: 2,
                channel_mask: 3,
                bitrate: 0,
                max_access_unit_bytes: 1024,
            },
            live: false,
            active: true,
            audio_gain: Some(vivid_sdk::AudioGain::UNITY.raw()),
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 0,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 1,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![video_source.clone(), audio_source.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: vec![video_key],
        });
        project_outer_timed_sources(&presenter, 2);
        let packet = media::audio_packet_body(AudioPacket {
            epoch: 1,
            packet_id: 1,
            pts_us: 0,
            dts_us: 0,
            duration_us: 20_000,
            trim_start_samples: 0,
            trim_end_samples: 0,
            data: &[0, 0, 0, 0],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 42,
            source: key,
            record_type: vivid_protocol::messages::AUDIO_PACKET,
            offset: 0,
            total: packet.len() as u32,
            last: true,
            bytes: packet,
        }));

        let (ack_sender, ack_receiver) = mpsc::channel();
        let (keyframe_sender, keyframe_receiver) = mpsc::channel();
        let (applied_sender, applied_receiver) = mpsc::channel();
        thread::spawn(move || {
            while let Ok(message) = server_reader.recv::<ClientMessage>() {
                match message {
                    ClientMessage::BridgeMediaAck {
                        delivery_id,
                        delivered,
                    } => {
                        let _ = ack_sender.send((delivery_id, delivered));
                    }
                    ClientMessage::BridgeNeedKeyframes(requests) => {
                        let _ = keyframe_sender.send(requests);
                    }
                    ClientMessage::BridgeApplied {
                        virtual_revision, ..
                    } => {
                        let _ = applied_sender.send(virtual_revision);
                    }
                    _ => {}
                }
            }
        });
        let requests = keyframe_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].source, video_key);
        assert_eq!(
            requests[0].reason,
            vivid_sdk::presenter::KEYFRAME_REASON_TRANSPORT_LOSS
        );
        let outer_audio = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("outer presenter did not receive linked-audio pre-roll");
        assert_eq!(
            outer_audio.record_type,
            vivid_protocol::messages::AUDIO_PACKET
        );
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (42, true),
            "the socket write must replenish pre-roll before returned outer credit"
        );
        assert!(!presenter.complete_bridge_delivery(outer_audio.delivery_id, true));
        for virtual_revision in 2..=8 {
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision,
                surfaces: vec![test_surface(video_key)],
                tracks: vec![video_source.clone(), audio_source.clone()],
                nodes: Vec::new(),
                videos_needing_keyframes: vec![video_key],
            });
        }
        assert!(
            keyframe_receiver
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "level-triggered recovery state must emit one request, not one per media projection"
        );

        let mut playing_video = video_source;
        playing_video.playing = true;
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 9,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![playing_video.clone(), audio_source.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        let packet = media::video_packet_body(VideoPacket {
            epoch: 1,
            packet_id: 1,
            pts_us: 0,
            dts_us: 0,
            duration_us: 33_000,
            key: true,
            data: &[0, 0, 0, 1, 0x65, 0x88],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 43,
            source: video_key,
            record_type: vivid_protocol::messages::VIDEO_PACKET,
            offset: 0,
            total: packet.len() as u32,
            last: true,
            bytes: packet,
        }));
        let outer_video = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("outer presenter did not receive the opening video keyframe");
        assert_eq!(
            outer_video.record_type,
            vivid_protocol::messages::VIDEO_PACKET
        );
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (43, true),
            "the first post-PLAY keyframe must reach the existing outer video source"
        );
        assert!(!presenter.complete_bridge_delivery(outer_video.delivery_id, true));
        let deadline = Instant::now() + Duration::from_secs(1);
        let (initial_outer_video, initial_outer_audio) = loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            let video = snapshot.sources.iter().find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Video(_)
                ) && source.playing
            });
            let audio = snapshot.sources.iter().find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Audio(_)
                ) && source.playing
            });
            if let (Some(video), Some(audio)) = (video, audio) {
                break (video.key, audio.key);
            }
            assert!(
                Instant::now() < deadline,
                "outer video source never entered PLAY"
            );
            thread::sleep(Duration::from_millis(2));
        };
        let packet = media::audio_packet_body(AudioPacket {
            epoch: 1,
            packet_id: 2,
            pts_us: 20_000,
            dts_us: 20_000,
            duration_us: 20_000,
            trim_start_samples: 0,
            trim_end_samples: 0,
            data: &[0, 0, 0, 0],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 44,
            source: key,
            record_type: vivid_protocol::messages::AUDIO_PACKET,
            offset: 0,
            total: packet.len() as u32,
            last: true,
            bytes: packet,
        }));
        let outer_audio = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("outer presenter did not receive post-PLAY audio");
        assert_eq!(
            outer_audio.record_type,
            vivid_protocol::messages::AUDIO_PACKET
        );
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (44, true),
            "post-PLAY audio retained a stop-and-wait hop instead of using outer flow control"
        );
        assert!(!presenter.complete_bridge_delivery(outer_audio.delivery_id, true));

        // Consume the outer video's entire one-record flow grant and deliberately leave that
        // packet unpresented. PAUSE cannot return this capacity: recovery has to replace the old
        // timed decoder before its keyframe can enter the outer hop.
        let stale_video = media::video_packet_body(VideoPacket {
            epoch: 1,
            packet_id: 2,
            pts_us: 33_000,
            dts_us: 33_000,
            duration_us: 33_000,
            key: false,
            data: &[0, 0, 0, 1, 0x41, 0x99],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 45,
            source: video_key,
            record_type: vivid_protocol::messages::VIDEO_PACKET,
            offset: 0,
            total: stale_video.len() as u32,
            last: true,
            bytes: stale_video,
        }));
        let stale_outer_video = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("outer presenter did not receive the packet that saturates old video flow");
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (45, true)
        );
        assert_ne!(stale_outer_video.delivery_id, 0);

        let mut paused_video = playing_video.clone();
        paused_video.playing = false;
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 10,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![paused_video, audio_source.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: vec![video_key],
        });
        let requests = keyframe_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].source, video_key);

        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            let replacement_video = snapshot.sources.iter().find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Video(_)
                )
            });
            let replacement_audio = snapshot.sources.iter().find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Audio(_)
                )
            });
            if replacement_video.is_some_and(|source| source.key != initial_outer_video)
                && replacement_audio.is_some_and(|source| source.key != initial_outer_audio)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "seek recovery did not replace the saturated outer timed decoder"
            );
            thread::sleep(Duration::from_millis(2));
        }
        loop {
            let revision = applied_receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("seek recovery projection was not acknowledged");
            if revision == 10 {
                break;
            }
        }

        let recovery_audio = media::audio_packet_body(AudioPacket {
            epoch: 2,
            packet_id: 3,
            pts_us: 10_000_000,
            dts_us: 10_000_000,
            duration_us: 20_000,
            trim_start_samples: 0,
            trim_end_samples: 0,
            data: &[0, 0, 0, 0],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 46,
            source: key,
            record_type: vivid_protocol::messages::AUDIO_PACKET,
            offset: 0,
            total: recovery_audio.len() as u32,
            last: true,
            bytes: recovery_audio,
        }));
        let outer_recovery_audio = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("replacement audio pre-roll never reached the outer presenter");
        assert_eq!(
            outer_recovery_audio.record_type,
            vivid_protocol::messages::AUDIO_PACKET
        );
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (46, true),
            "replacement audio must not wait for PLAY to acknowledge its socket write"
        );

        // Seeking pauses a source that has already played, then pre-rolls the replacement
        // generation's keyframe before publishing its new PLAY. That recovery keyframe must not
        // be mistaken for ordinary media arriving on a stopped source.
        let recovery_keyframe = media::video_packet_body(VideoPacket {
            epoch: 2,
            packet_id: 4,
            pts_us: 10_000_000,
            dts_us: 10_000_000,
            duration_us: 33_000,
            key: true,
            data: &[0, 0, 0, 1, 0x65, 0x99],
        })
        .unwrap();
        assert!(worker.queue_media(BridgeMedia {
            presentation: 0,
            generation: 0,
            delivery_id: 47,
            source: video_key,
            record_type: vivid_protocol::messages::VIDEO_PACKET,
            offset: 0,
            total: recovery_keyframe.len() as u32,
            last: true,
            bytes: recovery_keyframe,
        }));
        let outer_recovery = outer_media_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("paused seek recovery keyframe never reached the outer presenter");
        assert_eq!(
            outer_recovery.record_type,
            vivid_protocol::messages::VIDEO_PACKET
        );
        assert!(!presenter.complete_bridge_delivery(outer_recovery.delivery_id, true));
        assert_eq!(
            ack_receiver.recv_timeout(Duration::from_secs(1)).unwrap(),
            (47, true),
            "the paused recovery keyframe was rejected as stopped-source media"
        );
        assert!(
            keyframe_receiver
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "the replacement decoder's delayed initial request started a second recovery before PLAY"
        );

        let mut resumed_video = playing_video;
        resumed_video.play_request.start_pts_us = 10_000_000;
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 11,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![resumed_video.clone(), audio_source.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            let timed = snapshot
                .sources
                .iter()
                .filter(|source| {
                    source.key.track != 0
                        && matches!(
                            source.descriptor,
                            vivid_sdk::presenter::SourceDescriptor::Video(_)
                                | vivid_sdk::presenter::SourceDescriptor::Audio(_)
                        )
                })
                .collect::<Vec<_>>();
            if timed.len() == 2 && timed.iter().all(|source| source.playing) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "outer audio/video remained paused after the recovery PLAY"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(!presenter.complete_bridge_delivery(outer_recovery_audio.delivery_id, true));

        let mut quieter_audio = audio_source;
        let quieter_gain = vivid_sdk::AudioGain::from_percent(35).unwrap();
        quieter_audio.audio_gain = Some(quieter_gain.raw());
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 12,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![resumed_video.clone(), quieter_audio.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            if snapshot.sources.iter().any(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Audio(_)
                ) && source.audio_gain == Some(quieter_gain)
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "audio gain did not cross the vvmux outer bridge"
            );
            thread::sleep(Duration::from_millis(2));
        }

        // A lateness/decoder request comes from the still-live outer track. Forward it to the
        // nested producer, but keep that exact outer video/audio pair: replacing it replays the
        // same old keyframe and creates a self-sustaining recovery loop.
        let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
        let current_outer_video = snapshot
            .sources
            .iter()
            .find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Video(_)
                )
            })
            .unwrap()
            .key;
        let current_outer_audio = snapshot
            .sources
            .iter()
            .find(|source| {
                matches!(
                    source.descriptor,
                    vivid_sdk::presenter::SourceDescriptor::Audio(_)
                )
            })
            .unwrap()
            .key;
        let _ = presenter.request_keyframe(
            current_outer_video,
            None,
            vivid_sdk::presenter::KEYFRAME_REASON_DECODER_ERROR,
        );
        let requests = keyframe_receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("outer decoder request was not forwarded");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].source, video_key);
        assert_eq!(
            requests[0].reason,
            vivid_sdk::presenter::KEYFRAME_REASON_DECODER_ERROR
        );

        // This projection was queued before the server processed BridgeNeedKeyframes. Its empty
        // recovery set must not clear the in-place classification before the rising edge arrives.
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 13,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![resumed_video.clone(), quieter_audio.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        loop {
            let revision = applied_receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("stale pre-recovery projection was not acknowledged");
            if revision == 13 {
                break;
            }
        }
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 14,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![resumed_video.clone(), quieter_audio.clone()],
            nodes: Vec::new(),
            videos_needing_keyframes: vec![video_key],
        });
        loop {
            let revision = applied_receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("in-place recovery projection was not acknowledged");
            if revision == 14 {
                break;
            }
        }

        // Vyu answers NEED_KEYFRAME by advancing and flushing its channel. That increments the
        // virtual decoder-reset serial on the same falling-edge snapshot that clears recovery.
        // The outer decoder asked for this reset, so adopting the serial must not replace it.
        let mut recovered_video = resumed_video;
        recovered_video.decoder_reset_serial += 1;
        worker.replace_snapshot(BridgeSnapshot {
            overlay_input_epochs: Vec::new(),
            microphones: Vec::new(),
            generation: 0,
            virtual_revision: 15,
            surfaces: vec![test_surface(video_key)],
            tracks: vec![recovered_video, quieter_audio],
            nodes: Vec::new(),
            videos_needing_keyframes: Vec::new(),
        });
        loop {
            let revision = applied_receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("in-place recovery falling edge was not acknowledged");
            if revision == 15 {
                break;
            }
        }
        let snapshot = presenter.projection_snapshot(&HashSet::from([7]));
        assert!(snapshot.sources.iter().any(|source| {
            matches!(
                source.descriptor,
                vivid_sdk::presenter::SourceDescriptor::Video(_)
            ) && source.key == current_outer_video
        }));
        assert!(snapshot.sources.iter().any(|source| {
            matches!(
                source.descriptor,
                vivid_sdk::presenter::SourceDescriptor::Audio(_)
            ) && source.key == current_outer_audio
        }));
    }

    #[test]
    fn two_three_pane_tabs_restore_video_and_audio_after_showing_an_image() {
        for iteration in 0..3 {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory
                .path()
                .join(format!("outer-tab-recovery-{iteration}.sock"));
            let presenter = match VirtualVivid::start(socket.clone(), MediaConfig::default()) {
                Ok(presenter) => presenter,
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                    eprintln!("skipping tab recovery bridge socket test: {error}");
                    return;
                }
                Err(error) => panic!("virtual outer presenter start failed: {error}"),
            };
            let token = presenter.issue_pane_capability(7).unwrap();
            presenter.update_metrics(7, 80, 22, (10, 20));
            let bridge = vivid_gateway::OuterBridge::builder(
                Secret32::from_hex(&token).unwrap(),
                DisplayMetrics::default(),
            )
            .control_endpoint(presenter.endpoint())
            .build()
            .unwrap();

            let (message_sender, message_receiver) = mpsc::channel();
            let mut worker = BridgeWorker::spawn_with_sender(
                bridge,
                BridgeClientSender::new(move |message| {
                    message_sender.send(message).map_err(|_closed| {
                        io::Error::new(io::ErrorKind::BrokenPipe, "test message receiver closed")
                    })
                }),
                8,
            )
            .unwrap();
            let mut seen = Vec::new();

            let tabs = [[1_u64, 2, 3], [4_u64, 5, 6]];
            let tab_area = crate::layout::Rect {
                x: 0,
                y: 0,
                width: 80,
                height: 22,
            };
            let three_pane_tab = |panes: [u64; 3]| {
                let mut tree = crate::layout::TiledNode::leaf(panes[0]);
                tree.split(panes[0], panes[1], crate::ipc::Axis::Horizontal, tab_area)
                    .unwrap();
                tree.split(panes[1], panes[2], crate::ipc::Axis::Vertical, tab_area)
                    .unwrap();
                tree
            };
            let video_tab = three_pane_tab(tabs[0]);
            let image_tab = three_pane_tab(tabs[1]);
            assert_eq!(video_tab.pane_ids(), tabs[0]);
            assert_eq!(image_tab.pane_ids(), tabs[1]);
            let video_pane = tabs[0][1];
            let image_pane = tabs[1][1];
            let video_rect = video_tab.geometry(tab_area)[&video_pane].content();
            let image_rect = image_tab.geometry(tab_area)[&image_pane].content();
            let video_key = BridgeSourceKey {
                producer: video_pane,
                context: 1,
                surface: 7,
                track: 7,
            };
            let audio_key = BridgeSourceKey {
                producer: video_pane,
                context: 1,
                surface: 7,
                track: 8,
            };
            let play_request = vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 33_000,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            };
            let video_source = |playing, play_request| BridgeSource {
                decoder_reset_serial: 1,
                key: video_key,
                kind: BridgeSourceKind::Video {
                    codec_string: None,
                    decoder_config: None,
                    codec: "h264".into(),
                    packetization: "h264-annexb-au-v1".into(),
                    extradata: Vec::new(),
                    width: 16,
                    height: 16,
                    profile: 0,
                    level: 0,
                    bitrate: 0,
                    color_primaries: 1,
                    transfer: 1,
                    matrix: 1,
                    range: 1,
                    sar_num: 1,
                    sar_den: 1,
                    max_access_unit_bytes: 1024,
                },
                live: false,
                active: true,
                audio_gain: None,
                capture_policy: 0,
                descriptor: None,
                playing,
                eos_epoch: None,
                causation_id: None,
                play_request,
            };
            let audio_source = BridgeSource {
                decoder_reset_serial: 1,
                key: audio_key,
                kind: BridgeSourceKind::Audio {
                    codec_string: None,
                    linked_video: Some(video_key),
                    codec: "pcm_s16le".into(),
                    packetization: "pcm-packet-v1".into(),
                    extradata: Vec::new(),
                    sample_rate: 48_000,
                    channels: 2,
                    channel_mask: 3,
                    bitrate: 0,
                    max_access_unit_bytes: 1024,
                },
                live: false,
                active: true,
                audio_gain: Some(vivid_sdk::AudioGain::UNITY.raw()),
                capture_policy: 0,
                descriptor: None,
                playing: false,
                eos_epoch: None,
                causation_id: None,
                play_request: vivid_sdk::presenter::BridgePlayRequest {
                    minimum_buffer_us: 0,
                    ..play_request
                },
            };
            let video_node = BridgeNode {
                producer: video_key.producer,
                node: 1,
                fragment: 0,
                surface: test_surface(video_key).key,
                x: i64::from(video_rect.x) << 32,
                y: i64::from(video_rect.y) << 32,
                width: i64::from(video_rect.width) << 32,
                height: i64::from(video_rect.height) << 32,
                z_index: 0,
                visible: true,
                clip: vivid_sdk::presenter::BridgeClipRect {
                    x: i64::from(video_rect.x) << 32,
                    y: i64::from(video_rect.y) << 32,
                    width: i64::from(video_rect.width) << 32,
                    height: i64::from(video_rect.height) << 32,
                },
            };
            let outer_video = |snapshot: &vivid_sdk::presenter::ProjectionSnapshot| {
                snapshot
                    .sources
                    .iter()
                    .find(|source| {
                        matches!(
                            source.descriptor,
                            vivid_sdk::presenter::SourceDescriptor::Video(_)
                        )
                    })
                    .map(|source| (source.key, source.playing))
            };
            let video_packet = |packet_id, pts_us, key| {
                let key_access_unit = [0, 0, 0, 1, 0x65, 0x88];
                let delta_access_unit = [0, 0, 0, 1, 0x41, 0x9a];
                media::video_packet_body(VideoPacket {
                    epoch: 1,
                    packet_id,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: 33_000,
                    key,
                    data: if key {
                        &key_access_unit
                    } else {
                        &delta_access_unit
                    },
                })
                .unwrap()
            };
            let audio_packet = |packet_id, pts_us| {
                media::audio_packet_body(AudioPacket {
                    epoch: 1,
                    packet_id,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: 20_000,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                    data: &[0, 0, 0, 0],
                })
                .unwrap()
            };

            // Tab 1 becomes visible with all three panes, but only pane 2 contributes media. Deliver
            // linked-audio pre-roll before the authoritative PLAY transition.
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision: 1,
                surfaces: vec![test_surface(video_key)],
                tracks: vec![video_source(false, play_request), audio_source.clone()],
                nodes: vec![video_node.clone()],
                videos_needing_keyframes: Vec::new(),
            });
            let initial_applied = receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "initial tab 1 projection",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeApplied {
                            virtual_revision: 1,
                            ..
                        }
                    )
                },
            );
            let (bridge_instance_id, initial_attachment_generation) = match &seen[initial_applied] {
                ClientMessage::BridgeApplied {
                    bridge_instance_id,
                    outer_attachment_generations,
                    ..
                } => (
                    *bridge_instance_id,
                    outer_attachment_generations
                        .iter()
                        .find_map(|(source, generation)| {
                            (*source == video_key).then_some(*generation)
                        })
                        .unwrap(),
                ),
                _ => unreachable!(),
            };
            project_outer_timed_sources(&presenter, 2);
            let initial_audio = audio_packet(1, 0);
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 10,
                source: audio_key,
                record_type: vivid_protocol::messages::AUDIO_PACKET,
                offset: 0,
                total: u32::try_from(initial_audio.len()).unwrap(),
                last: true,
                bytes: initial_audio,
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "linked audio pre-roll acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 10,
                            delivered: true
                        }
                    )
                },
            );

            let initial_play_start = seen.len();
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision: 2,
                surfaces: vec![test_surface(video_key)],
                tracks: vec![video_source(true, play_request), audio_source.clone()],
                nodes: vec![video_node.clone()],
                videos_needing_keyframes: Vec::new(),
            });
            let initial_play_applied = receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "initial authoritative PLAY",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeApplied {
                            virtual_revision: 2,
                            ..
                        }
                    )
                },
            );
            let initial_play_trace = seen[initial_play_start..=initial_play_applied]
                .iter()
                .position(|message| {
                    matches!(
                        message,
                        ClientMessage::BridgeTrace {
                            event: BridgeMediaTraceEvent {
                                source: Some(source),
                                kind: MediaTraceKind::PlaybackControl {
                                    control: MediaPlaybackControl::Play,
                                    request: Some(request),
                                },
                                ..
                            },
                            ..
                        } if *source == video_key && *request == play_request
                    )
                });
            assert!(
                initial_play_trace.is_some(),
                "PLAY must be observable before its applied projection acknowledgement"
            );
            let opening_keyframe = video_packet(1, 0, true);
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 11,
                source: video_key,
                record_type: vivid_protocol::messages::VIDEO_PACKET,
                offset: 0,
                total: u32::try_from(opening_keyframe.len()).unwrap(),
                last: true,
                bytes: opening_keyframe,
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "opening video keyframe acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 11,
                            delivered: true
                        }
                    )
                },
            );

            let mut encoded = Vec::new();
            image::codecs::png::PngEncoder::new(&mut encoded)
                .write_image(
                    &[0xff, 0x40, 0x20, 0xff],
                    1,
                    1,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap();
            let image_key = BridgeSourceKey {
                producer: image_pane,
                context: 1,
                surface: 9,
                track: 9,
            };
            let image_source = BridgeSource {
                decoder_reset_serial: 1,
                key: image_key,
                kind: BridgeSourceKind::Image {
                    encoding: 1,
                    width: 1,
                    height: 1,
                    encoded_length: u32::try_from(encoded.len()).unwrap(),
                    sha256: None,
                },
                live: true,
                active: true,
                audio_gain: None,
                capture_policy: 0,
                descriptor: None,
                playing: false,
                eos_epoch: None,
                causation_id: None,
                play_request: vivid_sdk::presenter::BridgePlayRequest {
                    start_pts_us: 0,
                    minimum_buffer_us: 0,
                    maximum_latency_us: 500_000,
                    rate_32_32: 1_i64 << 32,
                    late_policy: 1,
                    loop_count: 0,
                    start_policy: 1,
                    hold_serial: None,
                },
            };
            let image_node = BridgeNode {
                producer: image_key.producer,
                node: 2,
                fragment: 0,
                surface: test_surface(image_key).key,
                x: i64::from(image_rect.x) << 32,
                y: i64::from(image_rect.y) << 32,
                width: i64::from(image_rect.width) << 32,
                height: i64::from(image_rect.height) << 32,
                z_index: 0,
                visible: true,
                clip: vivid_sdk::presenter::BridgeClipRect {
                    x: i64::from(image_rect.x) << 32,
                    y: i64::from(image_rect.y) << 32,
                    width: i64::from(image_rect.width) << 32,
                    height: i64::from(image_rect.height) << 32,
                },
            };

            // Switching tabs atomically removes tab 1's video/audio projection and replaces it with
            // the image owned by pane 2 of tab 2.
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision: 3,
                surfaces: vec![test_surface(image_key)],
                tracks: vec![image_source.clone()],
                nodes: vec![image_node.clone()],
                videos_needing_keyframes: Vec::new(),
            });
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "tab 2 image projection",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeApplied {
                            virtual_revision: 3,
                            ..
                        }
                    )
                },
            );
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 12,
                source: image_key,
                record_type: vivid_protocol::messages::IMAGE_DATA,
                offset: 0,
                total: u32::try_from(encoded.len()).unwrap(),
                last: true,
                bytes: encoded.clone(),
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "tab 2 image delivery acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 12,
                            delivered: true
                        }
                    )
                },
            );
            assert!(
                presenter.wait_for_retained_media(7, Duration::from_secs(2)),
                "tab 2 image never reached the outer presenter's retained state"
            );
            let image_snapshot = presenter.projection_snapshot(&HashSet::from([7]));
            assert_eq!(image_snapshot.sources.len(), 1);
            assert!(image_snapshot.sources[0].retained.is_some());
            assert!(outer_video(&image_snapshot).is_none());

            // Return to tab 1. Decoder recreation and the original authoritative PLAY must precede
            // the applied acknowledgement, and the recreated attachment must request a keyframe.
            let return_start = seen.len();
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision: 4,
                surfaces: vec![test_surface(video_key)],
                tracks: vec![video_source(true, play_request), audio_source.clone()],
                nodes: vec![video_node.clone()],
                videos_needing_keyframes: vec![video_key],
            });
            let return_applied = receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "tab 1 restored projection",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeApplied {
                            virtual_revision: 4,
                            ..
                        }
                    )
                },
            );
            let (return_bridge_instance, return_attachment_generation) = match &seen[return_applied]
            {
                ClientMessage::BridgeApplied {
                    bridge_instance_id,
                    outer_attachment_generations,
                    ..
                } => (
                    *bridge_instance_id,
                    outer_attachment_generations
                        .iter()
                        .find_map(|(source, generation)| {
                            (*source == video_key).then_some(*generation)
                        })
                        .unwrap(),
                ),
                _ => unreachable!(),
            };
            assert_eq!(
                return_bridge_instance, bridge_instance_id,
                "a tab switch reconciles sources without replacing the outer bridge session"
            );
            assert_eq!(
                initial_attachment_generation, 1,
                "the first independently allocated outer channel starts at generation one"
            );
            assert_eq!(
                return_attachment_generation, 1,
                "a replacement outer track owns a fresh identity and an independent generation"
            );
            let return_messages = &seen[return_start..=return_applied];
            project_outer_timed_sources(&presenter, 2);
            let recreated = return_messages
                .iter()
                .position(|message| {
                    matches!(
                        message,
                        ClientMessage::BridgeTrace {
                            event: BridgeMediaTraceEvent {
                                source: Some(source),
                                kind: MediaTraceKind::OuterTrackRecreated {
                                    playing: false,
                                    ..
                                },
                                ..
                            },
                            ..
                        } if *source == video_key
                    )
                })
                .expect("video decoder recreation was not traced");
            assert!(
                !return_messages.iter().any(|message| {
                    matches!(
                        message,
                        ClientMessage::BridgeTrace {
                            event: BridgeMediaTraceEvent {
                                source: Some(source),
                                kind: MediaTraceKind::PlaybackControl {
                                    control: MediaPlaybackControl::Play,
                                    ..
                                },
                                ..
                            },
                            ..
                        } if *source == video_key
                    )
                }),
                "replacement tracks must remain paused until Vyu publishes recovery PLAY"
            );
            let expected_recovery = BridgeKeyframeRequest {
                source: video_key,
                minimum_epoch: None,
                reason: vivid_sdk::presenter::KEYFRAME_REASON_TRANSPORT_LOSS,
            };
            let recovery_requested = return_messages
                .iter()
                .position(|message| {
                    matches!(
                        message,
                        ClientMessage::BridgeNeedKeyframes(requests)
                            if requests == std::slice::from_ref(&expected_recovery)
                    )
                })
                .expect("restored video recovery was not requested");
            assert!(
                recovery_requested < recreated,
                "producer recovery must be requested before rebuilding and acknowledging the replacement decoder"
            );
            // Snapshot state propagates PLAY across every active surface member, so it cannot
            // reveal whether the bridge actually named video or linked audio as the clock. Clear
            // the initial playback command and inspect the exact recovery command below.
            let _ = presenter.take_play_commands();

            // Vyu's fixed recovery behavior re-bases PLAY to the same-epoch recovery keyframe before
            // submitting that packet. The worker must apply that playback-only update before media.
            let recovery_pts_us = 8_033_333;
            let recovery_play = vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: recovery_pts_us,
                ..play_request
            };
            let recovery_play_start = seen.len();
            worker.replace_snapshot(BridgeSnapshot {
                overlay_input_epochs: Vec::new(),
                microphones: Vec::new(),
                generation: 0,
                virtual_revision: 5,
                surfaces: vec![test_surface(video_key)],
                tracks: vec![video_source(true, recovery_play), audio_source.clone()],
                nodes: vec![video_node],
                videos_needing_keyframes: Vec::new(),
            });
            let recovery_play_applied = receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "recovery PLAY rebase",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeApplied {
                            virtual_revision: 5,
                            ..
                        }
                    )
                },
            );
            assert!(
                seen[recovery_play_start..=recovery_play_applied]
                    .iter()
                    .any(|message| {
                        matches!(
                            message,
                            ClientMessage::BridgeTrace {
                                event: BridgeMediaTraceEvent {
                                    source: Some(source),
                                    kind: MediaTraceKind::PlaybackControl {
                                        control: MediaPlaybackControl::Play,
                                        request: Some(request),
                                    },
                                    ..
                                },
                                ..
                            } if *source == video_key && *request == recovery_play
                        )
                    }),
                "same-epoch recovery must publish its exact PLAY rebase before media"
            );

            let recovery_keyframe = video_packet(2, recovery_pts_us, true);
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 13,
                source: video_key,
                record_type: vivid_protocol::messages::VIDEO_PACKET,
                offset: 0,
                total: u32::try_from(recovery_keyframe.len()).unwrap(),
                last: true,
                bytes: recovery_keyframe,
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "same-epoch recovery keyframe acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 13,
                            delivered: true
                        }
                    )
                },
            );

            let resumed_audio = audio_packet(2, recovery_pts_us + 7_000);
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 14,
                source: audio_key,
                record_type: vivid_protocol::messages::AUDIO_PACKET,
                offset: 0,
                total: u32::try_from(resumed_audio.len()).unwrap(),
                last: true,
                bytes: resumed_audio,
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "resumed linked audio acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 14,
                            delivered: true
                        }
                    )
                },
            );

            let resumed_delta = video_packet(3, recovery_pts_us + 33_000, false);
            assert!(worker.queue_media(BridgeMedia {
                presentation: 0,
                generation: 0,
                delivery_id: 15,
                source: video_key,
                record_type: vivid_protocol::messages::VIDEO_PACKET,
                offset: 0,
                total: u32::try_from(resumed_delta.len()).unwrap(),
                last: true,
                bytes: resumed_delta,
            }));
            receive_bridge_message_until(
                &message_receiver,
                &mut seen,
                "post-recovery video delta acknowledgement",
                |message| {
                    matches!(
                        message,
                        ClientMessage::BridgeMediaAck {
                            delivery_id: 15,
                            delivered: true
                        }
                    )
                },
            );

            // A media ACK proves the write, not decoder readiness or PLAY. Wait for the
            // independently observed physical activation before asserting its clock state.
            let deadline = Instant::now() + Duration::from_secs(2);
            let restored = loop {
                let restored = presenter.projection_snapshot(&HashSet::from([7]));
                if outer_video(&restored).is_some_and(|(_, playing)| playing) {
                    break restored;
                }
                assert!(
                    Instant::now() < deadline,
                    "recovered output never resumed playback"
                );
                thread::sleep(Duration::from_millis(2));
            };
            assert_eq!(restored.nodes.len(), 1);
            assert!(outer_video(&restored).is_some_and(|(_, playing)| playing));
            let recovery_clocks = presenter.take_play_commands();
            assert_eq!(
                recovery_clocks.len(),
                1,
                "recovery must defer PLAY until the replacement slots are active"
            );
            assert!(
                restored.sources.iter().any(|source| {
                    source.key == recovery_clocks[0]
                        && matches!(
                            source.descriptor,
                            vivid_sdk::presenter::SourceDescriptor::Audio(_)
                        )
                }),
                "recovery PLAY must name linked audio so the physical output is configured and restarted"
            );
            for source in restored
                .sources
                .iter()
                .filter(|source| source.key.surface == video_key.surface && source.playing)
            {
                assert_eq!(
                    source.play_request.start_pts_us, recovery_pts_us,
                    "the outer audio/video clock must be re-based to the recovery keyframe"
                );
            }
            assert!(
                restored.sources.iter().all(|source| {
                    !matches!(
                        source.descriptor,
                        vivid_sdk::presenter::SourceDescriptor::Image(_)
                    )
                }),
                "the hidden image tab must not remain in the outer projection"
            );
        }
    }

    #[test]
    fn playback_only_snapshot_preserves_projection_and_linked_audio_state() {
        let video_key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 7,
        };
        let audio_key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 7,
            track: 8,
        };
        let video = |playing| BridgeSource {
            decoder_reset_serial: 1,
            key: video_key,
            kind: vivid_sdk::presenter::BridgeSourceKind::Video {
                codec_string: None,
                decoder_config: None,
                codec: "h264".into(),
                packetization: "h264-annexb-au-v1".into(),
                extradata: Vec::new(),
                width: 640,
                height: 360,
                profile: 100,
                level: 40,
                bitrate: 1_000_000,
                color_primaries: 1,
                transfer: 1,
                matrix: 1,
                range: 1,
                sar_num: 1,
                sar_den: 1,
                max_access_unit_bytes: 1_048_576,
            },
            live: false,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 100_000,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        let audio = BridgeSource {
            decoder_reset_serial: 1,
            key: audio_key,
            kind: vivid_sdk::presenter::BridgeSourceKind::Audio {
                codec_string: None,
                linked_video: Some(video_key),
                codec: "aac".into(),
                packetization: "aac-raw-au-v1".into(),
                extradata: Vec::new(),
                sample_rate: 48_000,
                channels: 2,
                channel_mask: 3,
                bitrate: 128_000,
                max_access_unit_bytes: 4096,
            },
            live: false,
            active: true,
            audio_gain: Some(vivid_sdk::AudioGain::UNITY.raw()),
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: vivid_sdk::presenter::BridgePlayRequest {
                start_pts_us: 0,
                minimum_buffer_us: 0,
                maximum_latency_us: 500_000,
                rate_32_32: 1_i64 << 32,
                late_policy: 1,
                loop_count: 0,
                start_policy: 1,
                hold_serial: None,
            },
        };
        let before = vec![video(false), audio.clone()];
        let after = vec![audio, video(true)];
        let surfaces = vec![test_surface(video_key)];

        assert_eq!(
            compare_projection(&surfaces, &before, &[], &surfaces, &after, &[]),
            ProjectionChange::PlaybackOnly
        );
        assert!(recreated_playing_video_sources(&before, &after).is_empty());
        assert_eq!(
            recreated_playing_video_sources(&[], &after),
            vec![video_key]
        );
        assert!(source_is_playing(&after, video_key));
        assert!(source_is_playing(&after, audio_key));

        let mut grouped = after.clone();
        for serial in 2_u64..=17 {
            let previous = grouped.clone();
            let group = [u8::try_from(serial).unwrap(); 16];
            let (first, second) = if serial % 2 == 0 {
                (audio_key, video_key)
            } else {
                (video_key, audio_key)
            };
            let first_source = grouped
                .iter_mut()
                .find(|source| source.key == first)
                .unwrap();
            first_source.decoder_reset_serial = serial;
            first_source.causation_id = Some(group);
            assert!(
                grouped_discontinuity_is_incomplete(&previous, &grouped),
                "serial {serial} projected the first half of a linked discontinuity"
            );

            let second_source = grouped
                .iter_mut()
                .find(|source| source.key == second)
                .unwrap();
            second_source.decoder_reset_serial = serial;
            second_source.causation_id = Some(group);
            assert!(
                !grouped_discontinuity_is_incomplete(&previous, &grouped),
                "serial {serial} did not release the complete linked discontinuity"
            );
        }

        let mut ungrouped_video_recovery = after.clone();
        ungrouped_video_recovery
            .iter_mut()
            .find(|source| source.key == video_key)
            .unwrap()
            .decoder_reset_serial += 1;
        assert!(
            !grouped_discontinuity_is_incomplete(&after, &ungrouped_video_recovery),
            "a track-scoped decoder recovery waited for unrelated linked audio"
        );

        let mut reset_video = after.clone();
        reset_video
            .iter_mut()
            .find(|source| source.key == video_key)
            .unwrap()
            .decoder_reset_serial += 1;
        let producer_resets =
            producer_decoder_resets(&after, &reset_video, &HashSet::from([video_key]));
        assert_eq!(
            producer_resets,
            HashSet::from([video_key]),
            "a producer reset already has a new-generation keyframe in flight"
        );
        let mut requested = HashSet::new();
        reconcile_requested_virtual_keyframes(
            &mut requested,
            &HashSet::from([video_key]),
            &producer_resets,
        );
        assert!(requested.contains(&video_key));
        reconcile_requested_virtual_keyframes(
            &mut requested,
            &HashSet::from([video_key]),
            &HashSet::new(),
        );
        assert!(
            !requested.insert(video_key),
            "a later snapshot in the same recovery episode emitted a second request"
        );
        reconcile_requested_virtual_keyframes(&mut requested, &HashSet::new(), &HashSet::new());
        assert!(
            requested.is_empty(),
            "the falling edge did not re-arm recovery"
        );
        assert!(
            producer_decoder_resets(&after, &reset_video, &HashSet::new()).is_empty(),
            "a serial change without a pending decoder request needs no recovery classification"
        );

        let node = |x: i64| BridgeNode {
            producer: 3,
            node: 1,
            fragment: 0,
            surface: test_surface(video_key).key,
            x: x << 32,
            y: 0,
            width: 4_i64 << 32,
            height: 2_i64 << 32,
            z_index: 0,
            visible: true,
            clip: vivid_sdk::presenter::BridgeClipRect {
                x: x << 32,
                y: 0,
                width: 4_i64 << 32,
                height: 2_i64 << 32,
            },
        };
        assert_eq!(
            compare_projection(
                &surfaces,
                &before,
                &[node(0)],
                &surfaces,
                &after,
                &[node(0)],
            ),
            ProjectionChange::PlaybackOnly
        );
        assert_eq!(
            compare_projection(
                &surfaces,
                &before,
                &[node(0)],
                &surfaces,
                &after,
                &[node(5)],
            ),
            ProjectionChange::SceneOnly,
            "a moved node must reconcile the scene without touching sources"
        );
        assert_eq!(
            compare_projection(&surfaces, &before, &[node(0)], &surfaces, &after, &[]),
            ProjectionChange::SceneOnly,
            "a removed node must reconcile the scene without touching sources"
        );
        assert_eq!(
            compare_projection(&[], &[], &[], &surfaces, &after, &[node(0)]),
            ProjectionChange::Sources
        );
        assert!(
            recreated_source_keys(&before, &after, false).is_empty(),
            "playback-only reordering rehydrates no retained bodies"
        );
        assert_eq!(
            recreated_source_keys(&[], &after, false),
            HashSet::from([video_key, audio_key]),
            "an initial projection creates every source"
        );
        assert_eq!(
            recreated_source_keys(&before, &after, true),
            HashSet::from([video_key, audio_key]),
            "a replacement outer session recreates every source"
        );

        let mut reset_audio = after.clone();
        reset_audio
            .iter_mut()
            .find(|source| source.key == audio_key)
            .unwrap()
            .decoder_reset_serial += 1;
        assert_eq!(
            compare_projection(&surfaces, &after, &[], &surfaces, &reset_audio, &[]),
            ProjectionChange::Sources,
            "a decoder reset must not be reduced to a playback-only update"
        );
        assert_eq!(
            recreated_source_keys(&after, &reset_audio, false),
            HashSet::from([audio_key]),
            "an audio-only reset must preserve unrelated outer tracks"
        );

        let image_key = BridgeSourceKey {
            producer: 3,
            context: 1,
            surface: 12,
            track: 12,
        };
        let mut with_image = after.clone();
        with_image.push(BridgeSource {
            decoder_reset_serial: 1,
            key: image_key,
            kind: BridgeSourceKind::Image {
                encoding: 1,
                width: 4,
                height: 4,
                encoded_length: 32,
                sha256: None,
            },
            live: true,
            active: true,
            audio_gain: None,
            capture_policy: 0,
            descriptor: None,
            playing: false,
            eos_epoch: None,
            causation_id: None,
            play_request: after[0].play_request,
        });
        assert_eq!(
            recreated_source_keys(&after, &with_image, false),
            HashSet::from([image_key]),
            "adding an image must not replay retained bodies for unchanged sources"
        );
    }

    include!("client_audit_tests.rs");
}
