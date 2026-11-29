//! Actor-owned permission to send keyboard input to a helper-backed foreground pane.

// Rust guideline compliant 2026-10-07

use std::io;
use std::process::{Command, Stdio};

use vivid_gateway::terminal_input::{KeyboardMode, legacy_key, legacy_paste};
use vivid_protocol::terminal_input::{Key, KeyLocation, KeyPhase, MAX_PASTE, MAX_TEXT};
use vivid_sdk::terminal_input_carrier::Frame;

use super::{PaneId, ServerMessage, SessionActor};

#[derive(Default)]
pub(super) struct Routes {
    next: u64,
    current: Option<Route>,
}

#[derive(Clone, Copy)]
struct Route {
    generation: u64,
    client: u64,
    pane: PaneId,
    active: bool,
    sequence: u64,
}

pub(super) fn helper_available() -> bool {
    Command::new("vvssh")
        .arg("--__pane-input-probe")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.code() == Some(25))
}

impl SessionActor {
    fn terminal_input_target(&self) -> Option<(u64, PaneId)> {
        if !self.config.general.typed_input || self.owned_ui_active() {
            return None;
        }
        let mut writers = self.clients.values().filter(|client| !client.read_only);
        let client = writers.next()?;
        if !client.terminal_input_available || !client.focused || writers.next().is_some() {
            return None;
        }
        let pane = self.attached_focus_pane()?;
        let state = self.panes.get(&pane)?;
        if !state.control.is_helper_backed()
            || state.exit_status.is_some()
            || state.copy.is_some()
            || self.active_tab().is_some_and(|tab| tab.sync_input)
            || self.vivid.overlay_has_focus(pane)
        {
            return None;
        }
        Some((client.id, pane))
    }

    pub(super) fn sync_terminal_input_route(&mut self) {
        let target = self.terminal_input_target();
        if target
            == self
                .terminal_input
                .current
                .map(|route| (route.client, route.pane))
        {
            return;
        }
        if let Some(old) = self.terminal_input.current.take() {
            if old.active {
                self.send_terminal_input_focus(old.pane, false);
            }
            if let Some(client) = self.clients.get(&old.client) {
                let _ = crate::ipc::send(&client.writer, &ServerMessage::TerminalInputRoute(None));
            }
        }
        let Some((client_id, pane)) = target else {
            return;
        };
        let Some(generation) = self.terminal_input.next.checked_add(1) else {
            return;
        };
        self.terminal_input.next = generation;
        if let Some(client) = self.clients.get(&client_id)
            && crate::ipc::send(
                &client.writer,
                &ServerMessage::TerminalInputRoute(Some(generation)),
            )
            .is_ok()
        {
            self.terminal_input.current = Some(Route {
                generation,
                client: client_id,
                pane,
                active: false,
                sequence: 0,
            });
        }
    }

    pub(super) fn set_terminal_input_active(&mut self, client: u64, generation: u64, active: bool) {
        let Some(route) = self.terminal_input.current else {
            return;
        };
        if route.generation != generation
            || route.client != client
            || route.active == active
            || (active && self.terminal_input_target() != Some((client, route.pane)))
        {
            return;
        }
        self.send_terminal_input_focus(route.pane, active);
        self.terminal_input.current = Some(Route { active, ..route });
    }

    fn send_terminal_input_focus(&self, id: PaneId, active: bool) {
        if let Some(pane) = self.panes.get(&id) {
            if active {
                pane.input.set_typed_input(true);
            }
            let result = pane.input.send_frame(&Frame::Focus(active)).and_then(|()| {
                if active && pane.terminal.modes().focus_reporting {
                    // The application may have attempted BIND while the outer lane was pending.
                    // Report the new focus acquisition even when the old BIND is still pending.
                    pane.input
                        .send_frame(&Frame::Reply(b"\x1b[O\x1b[I".to_vec()))?;
                }
                Ok(())
            });
            if result.is_err() {
                pane.control.terminate();
            }
            if !active {
                pane.input.set_typed_input(false);
            }
        }
    }

    pub(super) fn route_terminal_input(
        &mut self,
        client: u64,
        generation: u64,
        sequence: u64,
        mut event: Frame,
    ) -> io::Result<bool> {
        let Some(route) = self.terminal_input.current else {
            return Ok(false);
        };
        if !route.active
            || route.client != client
            || route.generation != generation
            || route.sequence.checked_add(1) != Some(sequence)
            || self.terminal_input_target() != Some((client, route.pane))
        {
            // Old traffic may still reach IPC while the foreground closes the superseded lane.
            return Ok(false);
        }
        let Some(pane) = self.panes.get(&route.pane) else {
            return Ok(false);
        };
        let modes = pane.terminal.modes();
        match &mut event {
            Frame::Key {
                usage,
                logical,
                location,
                modifiers,
                phase,
                text,
                legacy,
            } if logical.len() <= 16
                && text.is_none()
                && legacy.is_empty()
                && (*usage == 0 || (4..=0xe7).contains(usage))
                && *modifiers <= 0x7f =>
            {
                let location = [
                    KeyLocation::Standard,
                    KeyLocation::Left,
                    KeyLocation::Right,
                    KeyLocation::Numpad,
                ]
                .get(usize::from(*location))
                .copied()
                .ok_or_else(invalid_event)?;
                let phase = [KeyPhase::Press, KeyPhase::Repeat, KeyPhase::Release]
                    .get(usize::from(*phase))
                    .copied()
                    .ok_or_else(invalid_event)?;
                *legacy = legacy_key(
                    &Key {
                        usage: *usage,
                        logical: logical.clone(),
                        location,
                        modifiers: *modifiers,
                        phase,
                    },
                    KeyboardMode {
                        kitty: modes.keyboard_flags,
                        application_cursor: modes.application_cursor,
                    },
                );
            }
            Frame::Layout { text, legacy } | Frame::Text { text, legacy }
                if !text.is_empty() && text.len() <= MAX_TEXT && legacy.is_empty() =>
            {
                legacy.extend_from_slice(text.as_bytes());
            }
            Frame::Paste { text, legacy }
                if !text.is_empty() && text.len() <= MAX_PASTE && legacy.is_empty() =>
            {
                *legacy = legacy_paste(text, modes.bracketed_paste);
            }
            _ => return Err(invalid_event()),
        }
        pane.input.send_frame(&event)?;
        self.terminal_input.current = Some(Route { sequence, ..route });
        Ok(true)
    }
}

fn invalid_event() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid terminal input event")
}
