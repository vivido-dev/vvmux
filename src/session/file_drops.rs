//! File offers belong to one foreground attachment and one original pane producer.
use super::{Duration, HashMap, HashSet, Instant, ServerMessage, SessionActor};
use crate::ipc::{
    FILE_DROP_CHUNK, FILE_DROP_LIMIT, FILE_DROP_SLOTS, FileDropInput, FileDropOutput,
};
use vivid_protocol::file_drop::{FileResultCode, validate_suggested_name};
use vivid_sdk::presenter::{
    BridgeFileDropBinding, BridgeFileDropOffer, BridgeSurface, BridgeSurfaceKey,
};

#[derive(Default)]
pub(super) struct FileDrops {
    attachment: Option<(u64, u64)>,
    projected: HashSet<BridgeSurfaceKey>,
    published: Option<(Vec<BridgeFileDropBinding>, Option<u64>)>,
    observed_revision: Option<u64>,
    last_id: u64,
    pending: HashMap<u64, Pending>,
}

struct Pending {
    binding: BridgeFileDropBinding,
    stage: Stage,
}

enum Stage {
    Receiving {
        name: String,
        length: usize,
        bytes: Vec<u8>,
        deadline: Instant,
    },
    Offered(BridgeFileDropOffer),
}

fn result(id: u64, code: FileResultCode, basename: String) -> FileDropOutput {
    FileDropOutput::Result {
        id,
        code: code as u64,
        basename,
    }
}

impl FileDrops {
    pub(super) fn reconcile_surfaces(&mut self, surfaces: &[BridgeSurface]) {
        if self.attachment.is_some() {
            self.projected.clear();
            self.projected
                .extend(surfaces.iter().map(|surface| surface.key));
        }
    }
}

impl SessionActor {
    pub(super) fn clear_file_drops(&mut self) {
        if self.file_drops.attachment.take().is_some() {
            for pending in self.file_drops.pending.values() {
                if let Stage::Offered(offer) = &pending.stage {
                    self.vivid.cancel_file_drop(offer);
                }
            }
            self.vivid.enable_file_drop_relay(false);
        }
        self.file_drops = FileDrops::default();
    }

    pub(super) fn receive_file_drop(&mut self, client: u64, bridge: u64, message: FileDropInput) {
        if let FileDropInput::Capability(enabled) = message {
            if !enabled
                || !self
                    .presenter_client()
                    .is_some_and(|c| c.vivid && !c.read_only)
            {
                self.clear_file_drops();
            } else if self.file_drops.attachment != Some((client, bridge)) {
                self.clear_file_drops();
                self.file_drops.attachment = Some((client, bridge));
                self.vivid.enable_file_drop_relay(true);
            }
            return;
        }
        if self.file_drops.attachment != Some((client, bridge)) {
            return;
        }
        let reply = match message {
            FileDropInput::Begin {
                id,
                binding,
                name,
                length,
            } => {
                if id <= self.file_drops.last_id {
                    return;
                }
                self.file_drops.last_id = id;
                let length = length as usize;
                let bindings = self.vivid.file_drop_bindings();
                let visible = if binding.surface == 0 {
                    self.attached_focus_pane() == Some(binding.pane)
                        && bindings
                            .iter()
                            .filter(|b| b.pane == binding.pane && b.surface == 0)
                            .count()
                            == 1
                } else {
                    self.file_drops.projected.contains(&BridgeSurfaceKey {
                        producer: binding.producer,
                        context: binding.context,
                        surface: binding.surface,
                    }) && self
                        .attached_projections(self.content_area())
                        .iter()
                        .any(|p| p.pane_id == binding.pane)
                };
                if visible
                    && bindings.contains(&binding)
                    && length <= FILE_DROP_LIMIT
                    && length as u64 <= binding.maximum_file_bytes
                    && validate_suggested_name(&name).is_ok()
                    && self.file_drops.pending.len() < FILE_DROP_SLOTS
                    && !self
                        .file_drops
                        .pending
                        .values()
                        .any(|p| p.binding.producer == binding.producer)
                {
                    self.file_drops.pending.insert(
                        id,
                        Pending {
                            binding,
                            stage: Stage::Receiving {
                                name,
                                length,
                                bytes: Vec::new(),
                                // Allow the physical worker its full 60-second lifetime before reclaiming a lost reservation.
                                deadline: Instant::now() + Duration::from_secs(65),
                            },
                        },
                    );
                    FileDropOutput::Pull { id, offset: 0 }
                } else {
                    result(id, FileResultCode::Rejected, String::new())
                }
            }
            FileDropInput::Chunk {
                id,
                offset,
                bytes: chunk,
            } => {
                let Some(pending) = self.file_drops.pending.get_mut(&id) else {
                    return;
                };
                let Stage::Receiving {
                    name,
                    length,
                    bytes,
                    deadline,
                } = &mut pending.stage
                else {
                    return;
                };
                if offset as usize != bytes.len()
                    || chunk.len() != FILE_DROP_CHUNK.min(*length - bytes.len())
                {
                    self.file_drops.pending.remove(&id);
                    result(id, FileResultCode::Rejected, String::new())
                } else {
                    bytes.extend_from_slice(&chunk);
                    *deadline = Instant::now() + Duration::from_secs(10);
                    if bytes.len() < *length {
                        FileDropOutput::Pull {
                            id,
                            offset: bytes.len() as u32,
                        }
                    } else if let Ok(offer) =
                        self.vivid
                            .offer_file_drop(&pending.binding, name, std::mem::take(bytes))
                    {
                        pending.stage = Stage::Offered(offer);
                        return;
                    } else {
                        self.file_drops.pending.remove(&id);
                        result(id, FileResultCode::Rejected, String::new())
                    }
                }
            }
            FileDropInput::Cancel { id } => {
                if let Some(Pending {
                    stage: Stage::Offered(offer),
                    ..
                }) = self.file_drops.pending.remove(&id)
                {
                    self.vivid.cancel_file_drop(&offer);
                }
                return;
            }
            FileDropInput::Capability(_) => unreachable!(),
        };
        self.send_file_drop(bridge, reply);
    }

    fn send_file_drop(&self, bridge_instance_id: u64, message: FileDropOutput) -> bool {
        self.presenter_client().is_some_and(|client| {
            crate::ipc::send(
                &client.writer,
                &ServerMessage::FileDrop {
                    bridge_instance_id,
                    message,
                },
            )
            .is_ok()
        })
    }

    pub(super) fn service_file_drops(&mut self) {
        let Some((client, bridge)) = self.file_drops.attachment else {
            return;
        };
        if !self.is_presenter(client) || self.bridge_instance_id != Some(bridge) {
            self.clear_file_drops();
            return;
        }
        let focus = self.attached_focus_pane();
        let revision = self.vivid.revision();
        if self.file_drops.observed_revision != Some(revision)
            || self
                .file_drops
                .published
                .as_ref()
                .is_none_or(|(_, f)| *f != focus)
        {
            let bindings = self.vivid.file_drop_bindings();
            if self
                .file_drops
                .published
                .as_ref()
                .is_none_or(|(previous, f)| *previous != bindings || *f != focus)
            {
                if !self.send_file_drop(
                    bridge,
                    FileDropOutput::Bindings {
                        bindings: bindings.clone(),
                        focus,
                    },
                ) {
                    self.clear_file_drops();
                    return;
                }
                self.file_drops.published = Some((bindings, focus));
            }
            self.file_drops.observed_revision = Some(revision);
        }
        let Some((bindings, _)) = &self.file_drops.published else {
            return;
        };
        let mut replies = Vec::new();
        self.file_drops.pending.retain(|id, pending| {
            let outcome = match &pending.stage {
                Stage::Receiving { deadline, .. }
                    if Instant::now() >= *deadline || !bindings.contains(&pending.binding) =>
                {
                    Some((FileResultCode::Cancelled, String::new()))
                }
                Stage::Receiving { .. } => None,
                Stage::Offered(offer) => self
                    .vivid
                    .file_drop_result(offer)
                    .unwrap_or_else(|_| Some((FileResultCode::Cancelled, String::new()))),
            };
            if let Some((code, name)) = outcome {
                replies.push(result(*id, code, name));
                false
            } else {
                true
            }
        });
        for reply in replies {
            self.send_file_drop(bridge, reply);
        }
    }
}
