use std::io;
use std::ops::Deref;
use std::sync::mpsc;

use crate::config::Media as MediaConfig;
use crate::platform::{VirtualPresenterEndpoint, bind_virtual_presenter};

use vivid_sdk::presenter::MediaEvent;

pub struct VirtualVivid(vivid_sdk::presenter::VirtualVivid);

impl VirtualVivid {
    #[cfg(test)]
    pub fn start(endpoint: VirtualPresenterEndpoint, config: MediaConfig) -> io::Result<Self> {
        // Terminate media at the runtime: no caller hosts a media-event consumer, so successful
        // validation must return the ingress flow directly rather than park a delivery.
        let listener = bind_virtual_presenter(&endpoint)?;
        vivid_sdk::presenter::VirtualVivid::start_eventless(listener, config).map(Self)
    }

    pub fn start_with_events(
        endpoint: VirtualPresenterEndpoint,
        config: MediaConfig,
        events: Option<mpsc::SyncSender<MediaEvent>>,
    ) -> io::Result<Self> {
        let listener = bind_virtual_presenter(&endpoint)?;
        // Overlay hosting is advertised for every pane rather than gated per pane: one presenter
        // serves them all, and negotiation is producer-driven, so a plain shell that never asks
        // for the overlay profiles is unaffected by their being on offer.
        let presenter = vivid_sdk::presenter::VirtualVivid::start_configured(
            listener,
            vivid_sdk::presenter::PresenterConfig::terminal_with_overlay(config)
                .with_pane_session_leases(),
            events,
        )?;
        presenter.enable_overlay_host_relay();
        Ok(Self(presenter))
    }
}

impl Deref for VirtualVivid {
    type Target = vivid_sdk::presenter::VirtualVivid;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::thread;
    use std::time::{Duration, Instant};
    use vivid_sdk::presenter::PresenterListener;

    #[test]
    fn pane_presenter_waits_for_connection_or_shutdown_and_preserves_peer() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let first = bind_virtual_presenter(&a).unwrap();
        let second = bind_virtual_presenter(&b).unwrap();
        let wake = first.shutdown_handle().expect("blocking listener wake");
        let (sent, received) = mpsc::channel();
        let waiter = thread::spawn(move || {
            let result = first.accept().map(|_| ());
            sent.send(result).unwrap();
        });
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let start = Instant::now();
        wake.cancel();
        let error = received
            .recv_timeout(Duration::from_secs(1))
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        waiter.join().unwrap();
        eprintln!("idle pane presenter woke in {:?}", start.elapsed());
        assert!(!a.exists());
        let mut sender = UnixStream::connect(&b).unwrap();
        let mut peer = second.accept().unwrap();
        peer.set_read_deadline(Duration::from_millis(20)).unwrap();
        let mut byte = [0];
        assert_eq!(
            peer.reader.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        peer.set_read_deadline(Duration::from_secs(1)).unwrap();
        sender.write_all(b"x").unwrap();
        peer.reader.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }
}
