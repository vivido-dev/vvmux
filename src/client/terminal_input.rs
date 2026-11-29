//! The foreground attachment terminates its independently authenticated input grant.

// Rust guideline compliant 2026-10-07

use std::io;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use vivid_protocol::auth::Secret32;
use vivid_protocol::terminal_input::{Delivery, MAX_IN_FLIGHT, TextSource};
use vivid_sdk::terminal_input_carrier::Frame;
use vivid_sdk::{ProducerAuthentication, ProducerConfig, TerminalInputEvent, TerminalInputLane};
use zeroize::Zeroizing;

use crate::client_input::{ParsedInput, PrefixParser};
use crate::ipc::{ClientMessage, SharedWriter};

struct Credentials {
    endpoint: String,
    root_secret: Secret32,
}

impl Credentials {
    fn config(&self) -> ProducerConfig {
        ProducerConfig {
            endpoint_control: Some(self.endpoint.clone()),
            endpoint_interactive: Some(self.endpoint.clone()),
            authentication: ProducerAuthentication::Root {
                root_secret: Secret32::new(*self.root_secret.expose()),
            },
            producer_name: "vvmux-terminal-input".into(),
            producer_version: env!("CARGO_PKG_VERSION").into(),
            optional_profiles: vec![vivid_protocol::registry::TERMINAL_INPUT.into()],
            ..ProducerConfig::default()
        }
    }
}

pub(super) type Admission = (u64, u64, bool);

#[derive(Default)]
pub(super) struct InputBridge {
    credentials: Option<Credentials>,
    route: u64,
    sequence: u64,
    tried: bool,
    connecting: Option<mpsc::Receiver<Option<TerminalInputLane>>>,
    lane: Option<TerminalInputLane>,
    active: bool,
    suppress_layout: bool,
}

impl InputBridge {
    pub(super) fn from_env(opt_in: bool, media_secret: Option<&str>) -> Self {
        let credentials = opt_in
            .then(|| {
                let endpoint = std::env::var("VIVIDO_TERMINAL_INPUT_ENDPOINT").ok()?;
                let dedicated = std::env::var("VIVIDO_TERMINAL_INPUT_ROOT_SECRET")
                    .ok()
                    .map(Zeroizing::new);
                let root_secret =
                    Secret32::from_hex(dedicated.as_deref().map(String::as_str).or(media_secret)?)
                        .ok()?;
                Some(Credentials {
                    endpoint,
                    root_secret,
                })
            })
            .flatten();
        Self {
            credentials,
            ..Self::default()
        }
    }

    pub(super) fn available(&self) -> bool {
        self.credentials.is_some()
    }

    pub(super) fn needs_poll(&self) -> bool {
        self.route != 0
    }

    pub(super) fn poll(
        &mut self,
        route: u64,
        parser: &mut PrefixParser,
        writer: &SharedWriter,
        admissions: &mpsc::Receiver<Admission>,
    ) -> io::Result<bool> {
        if self.route != route {
            self.retire(parser, writer)?;
            self.route = route;
            self.sequence = 0;
            self.tried = false;
        }
        if let Some(connecting) = &self.connecting {
            match connecting.try_recv() {
                Ok(lane) => {
                    self.connecting = None;
                    if self.tried
                        && let Some(mut lane) = lane
                        && lane.bind().is_ok()
                    {
                        self.lane = Some(lane);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(false),
                Err(mpsc::TryRecvError::Disconnected) => self.connecting = None,
            }
        }
        if route == 0 {
            return Ok(false);
        }
        if !self.tried
            && let Some(config) = self.credentials.as_ref().map(Credentials::config)
        {
            self.tried = true;
            let (send, receive) = mpsc::sync_channel(1);
            thread::Builder::new()
                .name("vvmux-input-connect".into())
                .spawn(move || {
                    let _ = send.send(TerminalInputLane::connect(config).ok());
                })?;
            self.connecting = Some(receive);
        }
        let Some(lane) = &mut self.lane else {
            return Ok(false);
        };
        let mut detach = false;
        for _ in 0..MAX_IN_FLIGHT {
            let result = lane.try_poll(|event| match event {
                TerminalInputEvent::Input(item) => {
                    if let Some(event) =
                        encode(item, parser, writer, &mut self.suppress_layout, &mut detach)?
                    {
                        self.sequence = self.sequence.checked_add(1).ok_or_else(admission_error)?;
                        let sequence = self.sequence;
                        super::send_client(
                            writer,
                            &ClientMessage::TerminalInput {
                                route,
                                sequence,
                                event,
                            },
                        )?;
                        // The mux is the consumer on this hop. A socket write alone is not
                        // admission to the current pane's bounded input queue.
                        let deadline = Instant::now() + Duration::from_millis(250);
                        loop {
                            let (ack_route, ack_sequence, accepted) = admissions
                                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                                .map_err(io::Error::other)?;
                            if (ack_route, ack_sequence) == (route, sequence) {
                                if !accepted {
                                    return Err(admission_error());
                                }
                                break;
                            }
                        }
                    }
                    Ok(())
                }
                TerminalInputEvent::Release(_) => {
                    parser.reset_typed_input();
                    self.suppress_layout = false;
                    self.active = false;
                    super::send_client(
                        writer,
                        &ClientMessage::TerminalInputState {
                            route,
                            active: false,
                        },
                    )
                }
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unknown terminal input event",
                )),
            });
            if result.is_err() {
                self.retire(parser, writer)?;
                break;
            }
            if lane.is_active() && !self.active {
                super::send_client(
                    writer,
                    &ClientMessage::TerminalInputState {
                        route,
                        active: true,
                    },
                )?;
                self.active = true;
            }
            if detach || !result? {
                break;
            }
        }
        Ok(detach)
    }

    fn retire(&mut self, parser: &mut PrefixParser, writer: &SharedWriter) -> io::Result<()> {
        if let Some(lane) = self.lane.take() {
            lane.retire(|_| parser.reset_typed_input());
        }
        self.suppress_layout = false;
        if std::mem::take(&mut self.active) {
            super::send_client(
                writer,
                &ClientMessage::TerminalInputState {
                    route: self.route,
                    active: false,
                },
            )?;
        }
        Ok(())
    }
}

fn encode(
    input: Delivery,
    parser: &mut PrefixParser,
    writer: &SharedWriter,
    suppress_layout: &mut bool,
    detach: &mut bool,
) -> io::Result<Option<Frame>> {
    let event = match input {
        Delivery::Key(key) => {
            let (forward, commands) = parser.typed_key(&key);
            *suppress_layout = !forward;
            for command in commands {
                let message = match command {
                    ParsedInput::Action(action) => ClientMessage::Action(action),
                    ParsedInput::ClaimMedia => ClientMessage::ClaimMedia,
                    ParsedInput::Detach => {
                        super::send_client(writer, &ClientMessage::Detach)?;
                        *detach = true;
                        return Ok(None);
                    }
                    _ => continue,
                };
                super::send_client(writer, &message)?;
            }
            if !forward {
                return Ok(None);
            }
            Frame::Key {
                usage: key.usage,
                logical: key.logical,
                location: key.location as u8,
                modifiers: key.modifiers,
                phase: key.phase as u8,
                text: None,
                legacy: Vec::new(),
            }
        }
        Delivery::Text {
            source: TextSource::Layout,
            ..
        } if *suppress_layout => return Ok(None),
        Delivery::Text {
            source: TextSource::Layout,
            text,
        } => Frame::Layout {
            text,
            legacy: Vec::new(),
        },
        Delivery::Text { text, .. } => Frame::Text {
            text,
            legacy: Vec::new(),
        },
        Delivery::Paste(text) => Frame::Paste {
            text,
            legacy: Vec::new(),
        },
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown terminal input delivery",
            ));
        }
    };
    Ok(Some(event))
}

fn admission_error() -> io::Error {
    io::Error::other("nested terminal input was not admitted")
}
