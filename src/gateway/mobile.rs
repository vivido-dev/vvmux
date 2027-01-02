//! Mobile streams for the program that started this gateway with `--mobile-stdio`.
//!
//! That program carries out the commands of phones. The gateway only relays messages between it and
//! the tunnel, and understands none of them. VVTUN-2.md describes what the messages mean, and
//! docs/mobile-stdio.md the frames that this module reads and writes.
//!
//! One slow phone must not delay another. Each stream therefore has a queue of its own, and the
//! program sends no more than [`WINDOW`] messages before the phone's side has taken one.

// Rust guideline compliant 2026-10-07

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, BufWriter, Read, Write};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

use super::transport::{Frame, FrameSink, FrameStream, Payload};

/// Largest message of a mobile stream, in bytes (VVTUN-2).
pub(super) const MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// The slowest rate a relay may ask for, in bytes per second (VVTUN-2).
pub(super) const MIN_RATE: u64 = 256 * 1024;
/// Messages of one stream that may wait for a phone. It is enough to keep a fast connection busy,
/// and little enough that a slow one soon gets the newest view.
const WINDOW: usize = 4;
/// Messages from phones that may wait for the program, which reads all of them at once.
const MAX_WAITING_TEXTS: usize = 64;
/// Kind, stream and length in front of every payload.
const HEADER_BYTES: usize = 9;
/// How often a stream is pinged, and how long silence may last. That is three pings (VVTUN-2).
const PING_INTERVAL: Duration = Duration::from_secs(30);
const MAX_SILENCE: Duration = Duration::from_secs(90);
/// How a stream ends when this side has to end it.
const UNAVAILABLE: (u16, &str) = (1013, "unavailable");
const INVALID: (u16, &str) = (1008, "invalid");

/// What a frame holds. The numbers are part of the interface.
mod kind {
    pub(super) const STATUS: u8 = 1;
    pub(super) const OPEN: u8 = 2;
    pub(super) const TEXT: u8 = 3;
    pub(super) const BINARY: u8 = 4;
    pub(super) const CLOSE: u8 = 5;
    pub(super) const TAKEN: u8 = 6;
}

/// A frame for the program, and the place it takes in the queue until it is written.
struct Outgoing {
    kind: u8,
    stream: u32,
    payload: Vec<u8>,
    _slot: Option<OwnedSemaphorePermit>,
}

/// What the program sends to a phone.
#[derive(Debug, PartialEq, Eq)]
enum Message {
    Text(String),
    Binary(Payload),
    Close(u16, String),
}

/// The connection to the program.
pub(crate) struct Channel {
    /// It has no limit of its own. Texts are bounded by `texts`, and everything else by the number
    /// of open streams.
    outgoing: mpsc::UnboundedSender<Outgoing>,
    texts: Arc<Semaphore>,
    streams: Mutex<HashMap<u32, mpsc::Sender<Message>>>,
    last_stream: AtomicU32,
}

impl Channel {
    /// Connects to the program behind `input` and `output`.
    ///
    /// The receiver resolves when the program is gone. This gateway then has no purpose any more.
    pub(crate) fn start(
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
    ) -> io::Result<(Arc<Self>, oneshot::Receiver<()>)> {
        let (outgoing, frames) = mpsc::unbounded_channel();
        let channel = Arc::new(Self {
            outgoing,
            texts: Arc::new(Semaphore::new(MAX_WAITING_TEXTS)),
            streams: Mutex::default(),
            last_stream: AtomicU32::new(0),
        });
        let (gone, ended) = oneshot::channel();
        let reader = Arc::clone(&channel);
        thread::Builder::new()
            .name("vvmux-mobile-reader".into())
            .spawn(move || {
                if let Err(error) = reader.read_all(input) {
                    eprintln!("vvmux tunnel: unusable mobile command: {error}");
                }
                // Nobody listens any more once the gateway is ending by itself.
                let _ = gone.send(());
            })?;
        // Without a reader, the program is ending, which the other thread notices as well.
        thread::Builder::new()
            .name("vvmux-mobile-writer".into())
            .spawn(move || write_all(frames, output))?;
        Ok((channel, ended))
    }

    /// Tells the program about the gateway itself.
    pub(super) fn report(&self, status: &Value) {
        self.send(kind::STATUS, 0, status.to_string().into_bytes(), None);
    }

    /// Announces a phone that may use the sessions as `account`.
    pub(super) fn open(self: &Arc<Self>, account: &str, rate: u64) -> Stream {
        let id = self.last_stream.fetch_add(1, Ordering::Relaxed) + 1;
        // The end of a stream comes on top of the messages.
        let (sender, messages) = mpsc::channel(WINDOW + 1);
        self.streams().insert(id, sender);
        let opened = json!({"account": account, "rate": rate});
        self.send(kind::OPEN, id, opened.to_string().into_bytes(), None);
        Stream {
            channel: Arc::clone(self),
            id,
            messages,
        }
    }

    fn streams(&self) -> std::sync::MutexGuard<'_, HashMap<u32, mpsc::Sender<Message>>> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, kind: u8, stream: u32, payload: Vec<u8>, slot: Option<OwnedSemaphorePermit>) {
        // It fails only once the program is gone, and then this gateway ends.
        let _ = self.outgoing.send(Outgoing {
            kind,
            stream,
            payload,
            _slot: slot,
        });
    }

    fn read_all(&self, mut input: impl Read) -> io::Result<()> {
        while let Some((stream, message)) = read_message(&mut input)? {
            let mut streams = self.streams();
            // A stream that is not known has ended, which the program is about to learn.
            if let Some(sender) = streams.get(&stream)
                && sender.try_send(message).is_err()
            {
                // The program sent more than it may. Without a sender, the stream ends.
                streams.remove(&stream);
            }
        }
        Ok(())
    }
}

fn read_message(input: &mut impl Read) -> io::Result<Option<(u32, Message)>> {
    let mut header = [0; HEADER_BYTES];
    match input.read_exact(&mut header) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    let [a, b, c, d, kind, stream @ ..] = header;
    let length = u32::from_be_bytes([a, b, c, d]) as usize;
    if length > MAX_MESSAGE_BYTES {
        return Err(invalid("a frame is too long"));
    }
    let mut payload = vec![0; length];
    input.read_exact(&mut payload)?;
    let message = match kind {
        kind::TEXT => Message::Text(text(payload)?),
        kind::BINARY => Message::Binary(payload.into()),
        kind::CLOSE => {
            let Some((code, reason)) = payload.split_first_chunk() else {
                return Err(invalid("a close has no code"));
            };
            Message::Close(u16::from_be_bytes(*code), text(reason.to_vec())?)
        }
        _ => return Err(invalid("unknown kind of frame")),
    };
    Ok(Some((u32::from_be_bytes(stream), message)))
}

fn text(bytes: Vec<u8>) -> io::Result<String> {
    String::from_utf8(bytes).map_err(|_invalid| invalid("a text is not UTF-8"))
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn write_all(mut frames: mpsc::UnboundedReceiver<Outgoing>, output: impl Write) {
    let mut output = BufWriter::new(output);
    while let Some(frame) = frames.blocking_recv() {
        let length = (frame.payload.len() as u32).to_be_bytes();
        let written = output
            .write_all(&length)
            .and_then(|()| output.write_all(&[frame.kind]))
            .and_then(|()| output.write_all(&frame.stream.to_be_bytes()))
            .and_then(|()| output.write_all(&frame.payload))
            .and_then(|()| {
                if frames.is_empty() {
                    output.flush()
                } else {
                    Ok(())
                }
            });
        if written.is_err() {
            return;
        }
    }
}

/// One phone. Dropping it tells the program that the phone is gone.
pub(super) struct Stream {
    channel: Arc<Channel>,
    id: u32,
    messages: mpsc::Receiver<Message>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.channel.streams().remove(&self.id);
        self.channel.send(kind::CLOSE, self.id, Vec::new(), None);
    }
}

impl Stream {
    /// Relays messages until the phone, the program or the tunnel ends the stream.
    pub(super) async fn serve(
        mut self,
        mut sink: impl FrameSink,
        mut reader: impl FrameStream,
    ) -> io::Result<()> {
        let (channel, id) = (Arc::clone(&self.channel), self.id);
        let from_phone = async {
            loop {
                let frame = tokio::time::timeout(MAX_SILENCE, reader.next_frame())
                    .await
                    .map_err(|_elapsed| io::Error::from(io::ErrorKind::TimedOut))?;
                match frame.transpose()? {
                    Some(Frame::Text(text)) => {
                        let slot = Arc::clone(&channel.texts)
                            .acquire_owned()
                            .await
                            .map_err(io::Error::other)?;
                        channel.send(kind::TEXT, id, text.into_bytes(), Some(slot));
                    }
                    Some(Frame::Binary(_)) => return Err(invalid("a phone sent binary data")),
                    // The carrier answers pings by itself.
                    Some(Frame::Ping(_) | Frame::Pong(_)) => {}
                    Some(Frame::Close(_)) | None => return Ok(()),
                }
            }
        };
        let to_phone = async {
            let first = tokio::time::Instant::now() + PING_INTERVAL;
            let mut ping = tokio::time::interval_at(first, PING_INTERVAL);
            let close = loop {
                let message = tokio::select! {
                    message = self.messages.recv() => message,
                    _ = ping.tick() => {
                        sink.send_frame(Frame::Ping(Payload::new())).await?;
                        continue;
                    }
                };
                let frame = match message {
                    Some(Message::Text(text)) => Frame::Text(text),
                    Some(Message::Binary(bytes)) => Frame::Binary(bytes),
                    Some(Message::Close(code, reason)) => break (code, Cow::Owned(reason)),
                    None => break (UNAVAILABLE.0, Cow::Borrowed(UNAVAILABLE.1)),
                };
                sink.send_frame(frame).await?;
                channel.send(kind::TAKEN, id, Vec::new(), None);
            };
            io::Result::Ok(close)
        };
        let close = tokio::select! {
            result = from_phone => match result {
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    (INVALID.0, Cow::Borrowed(INVALID.1))
                }
                result => return result,
            },
            result = to_phone => result?,
        };
        sink.send_frame(Frame::Close(Some(close))).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{PipeReader, PipeWriter, pipe};

    /// The program at the other end of the pipes.
    struct Program {
        input: PipeReader,
        output: Option<PipeWriter>,
        ended: oneshot::Receiver<()>,
    }

    fn start() -> (Arc<Channel>, Program) {
        let (from_program, output) = pipe().unwrap();
        let (input, to_program) = pipe().unwrap();
        let (channel, ended) = Channel::start(from_program, to_program).unwrap();
        let program = Program {
            input,
            output: Some(output),
            ended,
        };
        (channel, program)
    }

    impl Program {
        fn read(&mut self) -> (u8, u32, String) {
            let mut header = [0; HEADER_BYTES];
            self.input.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u32::from_be_bytes(header[..4].try_into().unwrap()) as usize];
            self.input.read_exact(&mut payload).unwrap();
            (
                header[4],
                u32::from_be_bytes(header[5..].try_into().unwrap()),
                String::from_utf8(payload).unwrap(),
            )
        }

        fn write(&mut self, kind: u8, stream: u32, payload: &[u8]) {
            let mut frame = (payload.len() as u32).to_be_bytes().to_vec();
            frame.push(kind);
            frame.extend(stream.to_be_bytes());
            frame.extend(payload);
            self.output.as_mut().unwrap().write_all(&frame).unwrap();
        }
    }

    /// A phone whose sockets are queues.
    struct Phone {
        sent: mpsc::Sender<Frame>,
        received: mpsc::Receiver<Frame>,
    }

    struct Sink(mpsc::Sender<Frame>);
    struct Source(mpsc::Receiver<Frame>);

    impl FrameSink for Sink {
        async fn send_frame(&mut self, frame: Frame) -> io::Result<()> {
            self.0.send(frame).await.map_err(io::Error::other)
        }
    }

    impl FrameStream for Source {
        async fn next_frame(&mut self) -> Option<io::Result<Frame>> {
            self.0.recv().await.map(Ok)
        }
    }

    /// Connects a phone that reads `reads` messages ahead.
    fn connect(channel: &Arc<Channel>, account: &str, reads: usize) -> Phone {
        let (sent, source) = mpsc::channel(8);
        let (sink, received) = mpsc::channel(reads);
        let stream = channel.open(account, MIN_RATE);
        tokio::spawn(stream.serve(Sink(sink), Source(source)));
        Phone { sent, received }
    }

    fn opened(account: &str) -> String {
        json!({"account": account, "rate": MIN_RATE}).to_string()
    }

    fn is_close(frame: Option<Frame>, code: u16, reason: &str) -> bool {
        matches!(frame, Some(Frame::Close(Some((c, r)))) if c == code && r == reason)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn messages_keep_their_stream_and_order() {
        let (channel, mut program) = start();
        channel.report(&json!({"state": "ready"}));
        assert_eq!(program.read(), (1, 0, r#"{"state":"ready"}"#.to_owned()));
        let mut first = connect(&channel, "a", 8);
        assert_eq!(program.read(), (kind::OPEN, 1, opened("a")));
        let mut second = connect(&channel, "b", 8);
        assert_eq!(program.read(), (kind::OPEN, 2, opened("b")));

        for text in ["one", "two"] {
            first.sent.send(Frame::Text(text.into())).await.unwrap();
            assert_eq!(program.read(), (kind::TEXT, 1, text.to_owned()));
        }
        program.write(kind::TEXT, 2, b"hello");
        program.write(kind::BINARY, 2, &[0, 1]);
        assert!(matches!(second.received.recv().await, Some(Frame::Text(t)) if t == "hello"));
        assert!(
            matches!(second.received.recv().await, Some(Frame::Binary(b)) if b.as_ref() == [0, 1])
        );
        for _ in 0..2 {
            assert_eq!(program.read(), (kind::TAKEN, 2, String::new()));
        }

        program.write(kind::CLOSE, 2, b"\x03\xf0refused");
        assert!(is_close(second.received.recv().await, 1008, "refused"));
        assert_eq!(program.read(), (kind::CLOSE, 2, String::new()));
        // The other stream goes on, and ends when its phone leaves.
        program.write(kind::TEXT, 1, b"still here");
        assert!(matches!(first.received.recv().await, Some(Frame::Text(t)) if t == "still here"));
        assert_eq!(program.read(), (kind::TAKEN, 1, String::new()));
        drop(first);
        assert_eq!(program.read(), (kind::CLOSE, 1, String::new()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_phone_that_does_not_read_delays_nobody() {
        let (channel, mut program) = start();
        // One message waits in the socket of this phone, and one in the task that serves it.
        let mut slow = connect(&channel, "a", 1);
        let mut fast = connect(&channel, "a", 1);
        program.read();
        program.read();
        for _ in 0..WINDOW {
            program.write(kind::TEXT, 1, b"view");
        }
        assert_eq!(program.read(), (kind::TAKEN, 1, String::new()));
        program.write(kind::TEXT, 2, b"view");
        assert!(matches!(fast.received.recv().await, Some(Frame::Text(_))));
        assert_eq!(program.read(), (kind::TAKEN, 2, String::new()));

        // More than the window ends this stream, and no other.
        for _ in 0..=WINDOW {
            program.write(kind::TEXT, 1, b"too many");
        }
        program.write(kind::TEXT, 2, b"view");
        assert!(matches!(fast.received.recv().await, Some(Frame::Text(_))));
        let last = loop {
            match slow.received.recv().await {
                Some(Frame::Text(_)) => {}
                last => break last,
            }
        };
        assert!(is_close(last, 1013, "unavailable"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn binary_data_from_a_phone_is_invalid() {
        let (channel, mut program) = start();
        let mut phone = connect(&channel, "a", 8);
        program.read();
        phone
            .sent
            .send(Frame::Binary(Payload::from_static(b"x")))
            .await
            .unwrap();
        assert!(is_close(phone.received.recv().await, 1008, "invalid"));
        assert_eq!(program.read(), (kind::CLOSE, 1, String::new()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_end_of_the_program_is_noticed() {
        let (_channel, mut program) = start();
        drop(program.output.take());
        program.ended.await.unwrap();

        let (_channel, mut program) = start();
        // A frame that is longer than allowed is not read at all.
        let header = [0, 1, 0, 1, kind::TEXT, 0, 0, 0, 1];
        program.output.as_mut().unwrap().write_all(&header).unwrap();
        program.ended.await.unwrap();
    }
}
