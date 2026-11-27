//! Foreground half of the receiver-paced private file route.
use super::{
    BridgeClientSender, BridgeWorker, ClientMessage, HashMap, Mutex, TrackMediaQueues, io,
};
use crate::ipc::{FILE_DROP_CHUNK, FILE_DROP_SLOTS, FileDropInput, FileDropOutput};
use vivid_gateway::ExternalFileDropEvent;
use vivid_protocol::file_drop::FileResultCode;
use vivid_sdk::presenter::BridgeFileDropBinding;

#[derive(Default)]
pub(super) struct FileDrops {
    next_id: u64,
    pub(super) projection_changed: bool,
    files: HashMap<u64, PendingFile>,
    projection: Option<(Vec<BridgeFileDropBinding>, Option<u64>)>,
}

struct PendingFile {
    outer: u64,
    bytes: Option<Vec<u8>>,
    requested_offset: Option<u32>,
}

impl PendingFile {
    fn take_requested_chunk(&mut self, id: u64) -> Option<FileDropInput> {
        let bytes = self.bytes.as_ref()?;
        let offset = self.requested_offset.take()?;
        let tail = bytes.get(offset as usize..)?;
        Some(FileDropInput::Chunk {
            id,
            offset,
            bytes: tail[..FILE_DROP_CHUNK.min(tail.len())].to_vec(),
        })
    }
}

impl FileDrops {
    pub(super) fn service(
        &mut self,
        bridge: &mut vivid_gateway::OuterBridge,
        instance: u64,
        queues: &Mutex<TrackMediaQueues>,
        writer: &BridgeClientSender,
    ) -> io::Result<()> {
        let send = |message| {
            writer.send(ClientMessage::FileDrop {
                bridge_instance_id: instance,
                message,
            })
        };
        let messages = {
            let mut queues = queues.lock().unwrap();
            if queues.file_drop_overflow.take() == Some(instance) {
                return Err(io::Error::other("private file relay queue overflow"));
            }
            std::mem::take(&mut queues.file_drops)
        };
        for (generation, message) in messages {
            if generation != instance {
                continue;
            }
            match message {
                FileDropOutput::Bindings { bindings, focus } => {
                    self.projection_changed = true;
                    self.projection = Some((bindings, focus));
                }
                FileDropOutput::Pull { id, offset } => {
                    if let Some(file) = self.files.get_mut(&id) {
                        file.requested_offset = Some(offset);
                    }
                }
                FileDropOutput::Result { id, code, basename } => {
                    if let Some(file) = self.files.remove(&id) {
                        let _ = bridge.finish_file_drop(
                            file.outer,
                            FileResultCode::try_from(code)?,
                            basename,
                        );
                    }
                }
            }
        }
        // A media projection may create the physical surface after the binding arrives.
        if std::mem::take(&mut self.projection_changed)
            && let Some((bindings, focus)) = &self.projection
        {
            bridge.sync_file_drop_bindings(bindings, *focus)?;
        }
        for event in bridge.take_file_drop_events() {
            match event {
                ExternalFileDropEvent::Started {
                    id: outer,
                    binding,
                    suggested_name,
                    length,
                } => {
                    if self.files.len() >= FILE_DROP_SLOTS {
                        bridge.finish_file_drop(outer, FileResultCode::Rejected, String::new())?;
                        continue;
                    }
                    self.next_id = self
                        .next_id
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("file offer IDs exhausted"))?;
                    let id = self.next_id;
                    send(FileDropInput::Begin {
                        id,
                        binding,
                        name: suggested_name,
                        length: u32::try_from(length).map_err(io::Error::other)?,
                    })?;
                    self.files.insert(
                        id,
                        PendingFile {
                            outer,
                            bytes: None,
                            requested_offset: None,
                        },
                    );
                }
                ExternalFileDropEvent::Offer {
                    id: outer, bytes, ..
                } => {
                    if let Some(file) = self.files.values_mut().find(|file| file.outer == outer) {
                        file.bytes = Some(bytes);
                    }
                }
                ExternalFileDropEvent::Cancel { id: outer } => {
                    if let Some(id) = self
                        .files
                        .iter()
                        .find_map(|(&id, file)| (file.outer == outer).then_some(id))
                    {
                        self.files.remove(&id);
                        send(FileDropInput::Cancel { id })?;
                    }
                }
            }
        }
        for (&id, file) in &mut self.files {
            if let Some(chunk) = file.take_requested_chunk(id) {
                send(chunk)?;
            }
        }
        Ok(())
    }
}

impl BridgeWorker {
    pub(crate) fn queue_file_drop(&self, instance: u64, message: FileDropOutput) {
        let mut queue = self.media.lock().unwrap();
        if matches!(message, FileDropOutput::Bindings { .. }) {
            queue.file_drops.retain(|(key, old)| {
                *key != instance || !matches!(old, FileDropOutput::Bindings { .. })
            });
        }
        if queue.file_drops.len() >= 64 {
            queue.file_drops.clear();
            queue.file_drop_overflow = Some(instance);
        } else {
            queue.file_drops.push_back((instance, message));
        }
        if let Some(wake) = &self.media_wakeup {
            let _ = wake.try_send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PendingFile;
    use crate::ipc::FileDropInput;

    #[test]
    fn credit_before_spooling_completes_is_consumed_once() {
        let mut file = PendingFile {
            outer: 42,
            requested_offset: Some(0),
            bytes: None,
        };
        assert!(file.take_requested_chunk(9).is_none());
        file.bytes = Some(vec![0, 1]);
        assert_eq!(
            file.take_requested_chunk(9),
            Some(FileDropInput::Chunk {
                id: 9,
                offset: 0,
                bytes: vec![0, 1]
            })
        );
        assert!(file.take_requested_chunk(9).is_none());
    }
}
