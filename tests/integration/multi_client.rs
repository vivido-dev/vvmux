//! Several clients attached to one session at once.
//!
//! Terminal frames and retained visuals reach every capable client. Each test drives
//! real `vvmux attach` processes in real PTYs, and the media test gives each client its own
//! in-process outer Vivid presenter so it can see which one a pane's image actually reaches.
#![cfg(unix)]

use crate::common;

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde_json::Value;
use vivid_sdk::presenter::{
    MediaConfig, PresenterConfig, PresenterListener, SocketListener, VirtualVivid,
};
use vvmux_terminal::Terminal;
use vvmux_terminal::pty::{PtyControl, PtyProcess};

const SHOWN: &str = "MULTI-CLIENT-IMAGE-SHOWN";
/// Set only by the parent test on the producer's command line.
///
/// The pane's Vivid variables cannot serve as the marker: a test run from inside any Vivid
/// terminal inherits them from that terminal, and the child would then connect to it.
const IMAGE_PRODUCER_ENV: &str = "VVMUX_TEST_IMAGE_PRODUCER";

/// Runs only inside a vvmux pane: shows one image and keeps it on screen.
#[test]
#[ignore = "re-executed inside a pane by retained_images_reach_all_clients_across_claim_and_detach"]
fn image_producer_child() {
    if std::env::var_os(IMAGE_PRODUCER_ENV).is_none() {
        return;
    }
    let png = base64::engine::general_purpose::STANDARD
        .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        .unwrap();
    let mut pane = vivid_sdk::PaneSession::from_env().unwrap();
    pane.show_encoded_image(&png).unwrap();
    println!("{SHOWN}");
    std::thread::sleep(Duration::from_mins(1));
    let _ = pane.close();
}

struct SessionGuard {
    runtime: PathBuf,
    name: String,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = common::vvmux_command(&self.runtime)
            .args(["kill-session", "-t", &self.name])
            .output();
    }
}

/// One `vvmux attach` running in its own PTY, with its output replayed into an emulator.
struct Client {
    input: vvmux_terminal::pty::PtyInput,
    control: PtyControl,
    receiver: mpsc::Receiver<Vec<u8>>,
    transcript: Vec<u8>,
    columns: u16,
    rows: u16,
}

impl Client {
    fn attach(
        directory: &Path,
        session: &str,
        columns: u16,
        rows: u16,
        arguments: &str,
        vivid: &[(String, String)],
    ) -> Self {
        Self::attach_with_cell_size(directory, session, columns, rows, arguments, vivid, None)
    }

    fn attach_with_cell_size(
        directory: &Path,
        session: &str,
        columns: u16,
        rows: u16,
        arguments: &str,
        vivid: &[(String, String)],
        cells: Option<(u16, u16)>,
    ) -> Self {
        let mut environment = vec![
            (
                "XDG_RUNTIME_DIR".to_owned(),
                directory.display().to_string(),
            ),
            (
                "XDG_CONFIG_HOME".to_owned(),
                directory.display().to_string(),
            ),
            (
                "XDG_STATE_HOME".to_owned(),
                directory.join("state").display().to_string(),
            ),
            ("HOME".to_owned(), directory.display().to_string()),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
        ];
        environment.extend_from_slice(vivid);
        let parts = PtyProcess::spawn(
            std::ffi::OsStr::new("/bin/sh"),
            None,
            directory,
            columns,
            rows,
            &environment,
        )
        .unwrap();
        if let Some((width, height)) = cells {
            parts
                .control
                .resize_with_pixels(columns, rows, columns * width, rows * height)
                .unwrap();
        }
        let mut reader = parts.reader;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0; 8192];
            while let Ok(count) = reader.read(&mut bytes) {
                if count == 0 || sender.send(bytes[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        // A developer running the suite inside Vivido must not hand a text client their own
        // window's capability.
        let scrub = if vivid.iter().any(|(key, _)| key == "VIVID_ENDPOINT_CONTROL") {
            ""
        } else {
            "env -u VIVID_ENDPOINT_CONTROL -u VIVID_ROOT_SECRET "
        };
        parts
            .input
            .send(
                format!(
                    "exec {scrub}{} attach -t {session} {arguments}\n",
                    env!("CARGO_BIN_EXE_vvmux"),
                )
                .as_bytes(),
            )
            .unwrap();
        Self {
            input: parts.input,
            control: parts.control,
            receiver,
            transcript: Vec::new(),
            columns,
            rows,
        }
    }

    fn answer_graphics_probe(&mut self, supported: bool, typed_ahead: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.transcript.windows(3).any(|bytes| bytes == b"\x1b[c") {
            assert!(
                Instant::now() < deadline,
                "client never sent a graphics probe"
            );
            if let Ok(bytes) = self.receiver.recv_timeout(Duration::from_millis(10)) {
                self.transcript.extend(bytes);
            }
        }
        let start = self
            .transcript
            .windows(5)
            .position(|bytes| bytes == b"\x1b_Gi=")
            .unwrap()
            + 5;
        let id = self.transcript[start..]
            .split(|byte| *byte == b',')
            .next()
            .unwrap();
        let id = std::str::from_utf8(id).unwrap();
        let graphics = if supported {
            format!("\x1b_Gi={id};OK\x1b\\")
        } else {
            String::new()
        };
        self.send(format!("{typed_ahead}{graphics}\x1b[?62;4c").as_bytes());
    }

    fn send(&self, bytes: &[u8]) {
        self.input.send(bytes).unwrap();
    }

    /// Left-click and release at a zero-based cell of this client's own terminal.
    fn click(&self, x: u16, y: u16) {
        let (column, row) = (x + 1, y + 1);
        self.send(format!("\x1b[<0;{column};{row}M\x1b[<0;{column};{row}m").as_bytes());
    }

    /// Wait until this client's screen satisfies `reached`.
    fn wait_for(&mut self, what: &str, reached: impl Fn(&Terminal) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let mut screen = Terminal::new(usize::from(self.rows), usize::from(self.columns), 0);
            screen.feed(&self.transcript);
            if reached(&screen) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "client never showed {what}; screen:\n{}",
                screen.visible_text(0)
            );
            match self.receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(bytes) => {
                    if self.transcript.len() > 4 * 1024 * 1024 {
                        self.transcript.drain(..2 * 1024 * 1024);
                    }
                    self.transcript.extend(bytes);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("client exited before it showed {what}")
                }
            }
        }
    }

    fn wait_for_text(&mut self, needle: &str) {
        self.wait_for(needle, |screen| screen.visible_text(0).contains(needle));
    }

    /// What this client shows now, after everything it has received so far.
    fn screen_text(&mut self) -> String {
        while let Ok(bytes) = self.receiver.try_recv() {
            self.transcript.extend(bytes);
        }
        let mut screen = Terminal::new(usize::from(self.rows), usize::from(self.columns), 0);
        screen.feed(&self.transcript);
        screen.visible_text(0)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.control.terminate_blocking();
    }
}

fn temporary_runtime(prefix: &str) -> tempfile::TempDir {
    // Short root: the runtime directory holds the session socket, whose path must fit `sun_path`.
    let directory = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap();
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    directory
}

fn unique(label: &str) -> String {
    format!(
        "{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn message(runtime: &Path, config: &Path, session: &str, arguments: &[&str]) -> Output {
    common::vvmux_command(runtime)
        .args(["--config", config.to_str().unwrap(), "msg", "-t", session])
        .args(arguments)
        .output()
        .unwrap()
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "command failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn list_clients(runtime: &Path, config: &Path, session: &str) -> Value {
    json(message(runtime, config, session, &["list-clients"]))
}

/// Poll `list-clients` until `reached` holds, and return that listing.
fn wait_for_clients(
    runtime: &Path,
    config: &Path,
    session: &str,
    what: &str,
    reached: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let listing = list_clients(runtime, config, session);
        if reached(&listing) {
            return listing;
        }
        assert!(Instant::now() < deadline, "never saw {what}: {listing}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn client_ids(listing: &Value) -> Vec<u64> {
    listing["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|client| client["client_id"].as_u64().unwrap())
        .collect()
}

fn pane_text(runtime: &Path, config: &Path, session: &str, pane: &str) -> String {
    let output = message(
        runtime,
        config,
        session,
        &["get-text", "--source", "recent", "--pane-id", pane],
    );
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn write_echo_session(directory: &Path, extra_general: &str) -> PathBuf {
    let shell = directory.join("fixture-shell");
    fs::write(
        &shell,
        br#"#!/bin/sh
printf 'READY\n'
while IFS= read -r line; do printf 'OUT:%s\n' "$line"; done
"#,
    )
    .unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
    let config = directory.join("config.toml");
    fs::write(
        &config,
        format!(
            "[general]\nshell = {:?}\nrender_interval_ms = 1\n{extra_general}",
            shell.to_str().unwrap()
        ),
    )
    .unwrap();
    config
}

fn create_detached(runtime: &Path, config: &Path, session: &str) {
    let output = common::vvmux_command(runtime)
        .args([
            "--config",
            config.to_str().unwrap(),
            "new",
            "-d",
            "-s",
            session,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const KITTY_RESET: &[u8] = b"\x1b_Ga=d,d=R,x=1,y=4294967295,q=2\x1b\\";

fn reset_count(client: &mut Client) -> usize {
    let _ = client.screen_text();
    client
        .transcript
        .windows(KITTY_RESET.len())
        .filter(|bytes| *bytes == KITTY_RESET)
        .count()
}

#[test]
fn vivido_probe_preserves_typed_ahead_and_sentinel_only_hosts_stay_incapable() {
    let directory = temporary_runtime("vvqp-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "");
    let session = unique("probe");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    let candidate = [("TERM".to_owned(), "vivido".to_owned())];
    let mut first = Client::attach(&runtime, &session, 90, 20, "", &candidate);
    first.answer_graphics_probe(true, "typed-during-positive-probe\n");
    first.wait_for_text("OUT:typed-during-positive-probe");
    let mut second = Client::attach(&runtime, &session, 90, 20, "", &candidate);
    second.answer_graphics_probe(false, "typed-during-negative-probe\n");
    second.wait_for_text("OUT:typed-during-negative-probe");
    let listing = wait_for_clients(
        &runtime,
        &config,
        &session,
        "both probed clients",
        |listing| client_ids(listing).len() == 2,
    );
    assert_eq!(listing["clients"][0]["kitty_graphics"], true);
    assert_eq!(listing["clients"][1]["kitty_graphics"], false);
    let text = pane_text(&runtime, &config, &session, "1");
    assert!(
        !text.contains("62;4c"),
        "the sentinel leaked into pane input: {text}"
    );
    assert!(
        !text.contains(";OK"),
        "the graphics response leaked into pane input: {text}"
    );
}

#[test]
fn kitty_presenter_demotion_resets_only_its_host_once_and_other_clients_keep_working() {
    let directory = temporary_runtime("vvkg-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "");
    let session = unique("kitty");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    let kitty = [("TERM".to_owned(), "xterm-kitty".to_owned())];
    let mut first = Client::attach(&runtime, &session, 90, 20, "", &kitty);
    first.wait_for_text("READY");
    let mut second = Client::attach(&runtime, &session, 90, 20, "", &kitty);
    second.wait_for_text("READY");
    assert_eq!(reset_count(&mut first), 0);
    assert_eq!(reset_count(&mut second), 0);
    // A non-candidate has no output between the shell's exec echo and alternate-screen entry.
    let mut text = Client::attach(&runtime, &session, 90, 20, "", &[]);
    text.wait_for_text("READY");
    let alternate = text
        .transcript
        .windows(b"\x1b[?1049h".len())
        .position(|bytes| bytes == b"\x1b[?1049h")
        .unwrap();
    assert!(
        !text.transcript[..alternate]
            .windows(3)
            .any(|bytes| bytes == b"\x1b_G")
    );

    second.send(b"\x02M");
    wait_for_clients(
        &runtime,
        &config,
        &session,
        "claimed Kitty presenter",
        |listing| {
            let clients = listing["clients"].as_array().unwrap();
            clients.len() == 3 && listing["presenter_client_id"] == clients[1]["client_id"]
        },
    );
    second.send(b"after-claim\n");
    first.wait_for_text("OUT:after-claim");
    second.wait_for_text("OUT:after-claim");
    text.wait_for_text("OUT:after-claim");
    assert_eq!(reset_count(&mut first), 1);
    assert_eq!(reset_count(&mut second), 0);
    assert_eq!(reset_count(&mut text), 0);
    second.send(b"next-repaint\n");
    first.wait_for_text("OUT:next-repaint");
    assert_eq!(reset_count(&mut first), 1);

    second.send(b"\x02d");
    second.wait_for("Kitty teardown", |screen| !screen.alternate_screen());
    assert_eq!(reset_count(&mut second), 1);
    first.send(b"unrelated-client-alive\n");
    first.wait_for_text("OUT:unrelated-client-alive");
    text.wait_for_text("OUT:unrelated-client-alive");
    text.send(b"\x02d");
    text.wait_for("text teardown", |screen| !screen.alternate_screen());
    assert_eq!(reset_count(&mut text), 0);
}

#[test]
fn clients_share_a_session_and_detaching_one_leaves_the_others_intact() {
    let directory = temporary_runtime("vvmc-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "window_size = \"smallest\"\n");
    let session = unique("multi");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };

    let mut first = Client::attach(&runtime, &session, 90, 20, "", &[]);
    first.wait_for_text("READY");
    wait_for_clients(&runtime, &config, &session, "one client", |listing| {
        client_ids(listing).len() == 1
    });
    // Attaching without -d joins: nothing is replaced.
    let mut second = Client::attach(&runtime, &session, 70, 16, "", &[]);
    second.wait_for_text("READY");
    let listing = wait_for_clients(&runtime, &config, &session, "two clients", |listing| {
        client_ids(listing).len() == 2
    });
    // Neither terminal can show media, so neither presents it.
    assert!(listing["presenter_client_id"].is_null(), "{listing}");
    // `smallest` lays the panes out for the smaller terminal, so neither client is clipped.
    assert_eq!(listing["layout"]["columns"], 70, "{listing}");
    assert_eq!(listing["layout"]["rows"], 16, "{listing}");

    // Input from either client reaches the shared pane, and both see the result.
    first.send(b"from-first\n");
    second.wait_for_text("OUT:from-first");
    first.wait_for_text("OUT:from-first");
    second.send(b"from-second\n");
    first.wait_for_text("OUT:from-second");
    second.wait_for_text("OUT:from-second");

    // A prompt belongs to the client that opened it: only that client sees it, and the other
    // client's keys go past it to the focused pane.
    first.send(b"\x02,");
    first.wait_for_text("rename tab");
    second.send(b"past-prompt\n");
    second.wait_for_text("OUT:past-prompt");
    first.wait_for_text("OUT:past-prompt");
    assert!(
        !second.screen_text().contains("rename tab"),
        "another client's prompt was drawn on this one"
    );
    first.send(b"\x1b");
    first.wait_for("the prompt to close", |screen| {
        !screen.visible_text(0).contains("rename tab")
    });

    // A read-only client watches without typing.
    let mut watcher = Client::attach(&runtime, &session, 90, 20, "-r", &[]);
    watcher.wait_for_text("OUT:from-second");
    let listing = wait_for_clients(&runtime, &config, &session, "a watcher", |listing| {
        client_ids(listing).len() == 3
    });
    let read_only = listing["clients"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|client| client["read_only"] == true)
        .count();
    assert_eq!(read_only, 1, "{listing}");
    watcher.send(b"from-watcher\n");
    first.send(b"after-watcher\n");
    watcher.wait_for_text("OUT:after-watcher");
    assert!(
        !pane_text(&runtime, &config, &session, "1").contains("from-watcher"),
        "a read-only client's keys reached the pane"
    );

    // Detaching the second client leaves the others attached and working; its geometry no
    // longer constrains the layout.
    second.send(b"\x02d");
    second.wait_for("the second client to leave", |screen| {
        !screen.alternate_screen()
    });
    let listing = wait_for_clients(&runtime, &config, &session, "two clients left", |listing| {
        client_ids(listing).len() == 2
    });
    assert_eq!(listing["layout"]["columns"], 90, "{listing}");
    first.send(b"after-detach\n");
    first.wait_for_text("OUT:after-detach");
    watcher.wait_for_text("OUT:after-detach");

    // Automation can detach one client by ID without touching another.
    let watcher_id = listing["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|client| client["read_only"] == true)
        .and_then(|client| client["client_id"].as_u64())
        .unwrap();
    json(message(
        &runtime,
        &config,
        &session,
        &["detach-client", "--client-id", &watcher_id.to_string()],
    ));
    watcher.wait_for("the watcher to be detached", |screen| {
        !screen.alternate_screen()
    });
    wait_for_clients(&runtime, &config, &session, "one client left", |listing| {
        client_ids(listing).len() == 1
    });
    first.send(b"still-here\n");
    first.wait_for_text("OUT:still-here");
    let missing = message(
        &runtime,
        &config,
        &session,
        &["detach-client", "--client-id", &watcher_id.to_string()],
    );
    assert!(
        !missing.status.success(),
        "a departed client was detached twice"
    );
}

fn row_text(screen: &Terminal, row: isize) -> String {
    screen.extract_rows_physical(row, 1)
}

fn layout(runtime: &Path, config: &Path, session: &str) -> Value {
    json(message(runtime, config, session, &["layout"]))
}

/// Poll `layout` until `reached` holds, and return it.
fn wait_for_layout(
    runtime: &Path,
    config: &Path,
    session: &str,
    what: &str,
    reached: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let layout = layout(runtime, config, session);
        if reached(&layout) {
            return layout;
        }
        assert!(Instant::now() < deadline, "never saw {what}: {layout}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn clicking_a_pane_uses_the_drawn_split_before_latest_sizing_changes() {
    let directory = temporary_runtime("vvmt-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "window_size = \"latest\"\n");
    let session = unique("latest");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    json(message(
        &runtime,
        &config,
        &session,
        &["split", "horizontal", "--pane-id", "1"],
    ));
    let mut bare = Client::attach(&runtime, &session, 100, 30, "--tab-view hidden", &[]);
    bare.wait_for("both panes", |screen| {
        row_text(screen, 0).matches('┌').count() == 2
    });
    let sidebar = Client::attach(&runtime, &session, 100, 30, "--tab-view left", &[]);
    wait_for_layout(
        &runtime,
        &config,
        &session,
        "the sidebar layout",
        |layout| layout["area"]["width"] == 76,
    );
    sidebar.click(30, 10);
    wait_for_layout(&runtime, &config, &session, "left focus", |layout| {
        layout["tabs"][0]["focused_pane_id"] == 1
    });
    // The split is at 38. Recomputing the layout at 100 columns before hit testing
    // would move the divider to 50 and deliver this click to the left pane.
    bare.click(44, 10);
    wait_for_layout(&runtime, &config, &session, "right focus", |layout| {
        layout["tabs"][0]["focused_pane_id"] == 2 && layout["area"]["width"] == 76
    });
    bare.send(b"typing");
    wait_for_layout(
        &runtime,
        &config,
        &session,
        "typing resizes the panes",
        |layout| layout["area"]["width"] == 100,
    );
}

/// Clients of one session may each put the tab list elsewhere, or nowhere. The panes then start
/// at a different cell on each terminal, and a click must mean the pane drawn under it.
#[test]
fn each_client_can_place_the_tab_list_for_itself() {
    let directory = temporary_runtime("vvmt-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "window_size = \"smallest\"\n");
    let session = unique("views");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    let send = |arguments: &[&str]| json(message(&runtime, &config, &session, arguments));
    send(&["split", "horizontal", "--pane-id", "1"]);
    send(&["rename-tab", "--name", "work"]);
    send(&["new-tab", "--name", "logs"]);
    let tabs = layout(&runtime, &config, &session);
    let (work, logs) = (
        tabs["tabs"][0]["tab_id"].clone(),
        tabs["tabs"][1]["tab_id"].clone(),
    );
    send(&["select-tab", "--tab-id", &work.to_string()]);

    let mut bar = Client::attach(&runtime, &session, 100, 30, "", &[]);
    let instance = tabs["session_instance"].as_str().unwrap();
    let mut bare = Client::attach(
        &runtime,
        &session,
        100,
        30,
        &format!("--tab-view hidden --expect-instance {instance}"),
        &[],
    );
    let mut sidebar = Client::attach(&runtime, &session, 100, 30, "--tab-view left", &[]);
    let listing = wait_for_clients(&runtime, &config, &session, "three clients", |listing| {
        client_ids(listing).len() == 3
    });
    let mut views = listing["clients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|client| client["tab_view"].as_str().unwrap())
        .collect::<Vec<_>>();
    views.sort_unstable();
    assert_eq!(views, ["bottom", "hidden", "left"], "{listing}");
    // The bar takes a row and the sidebar 24 columns, so 76x29 is what all three have room for.
    let area = wait_for_layout(&runtime, &config, &session, "the shared area", |layout| {
        layout["area"]["width"] == 76
    })["area"]
        .clone();
    assert_eq!(
        (&area["x"], &area["y"], &area["height"]),
        (&0.into(), &0.into(), &29.into()),
        "{area}"
    );

    // Only the clients that want a tab list have one, and the panes start beside it.
    bar.wait_for("a tab bar in the last row", |screen| {
        row_text(screen, 29).contains("logs") && row_text(screen, 0).starts_with('┌')
    });
    sidebar.wait_for("a sidebar left of the panes", |screen| {
        let text = screen.visible_text(0);
        text.contains("logs") && row_text(screen, 0).chars().nth(24) == Some('┌')
    });
    bare.wait_for("panes and no tab list", |screen| {
        let text = screen.visible_text(0);
        text.contains("READY") && !text.contains("logs") && row_text(screen, 0).starts_with('┌')
    });

    let focused = |pane: u64| {
        wait_for_layout(&runtime, &config, &session, "the clicked pane", |layout| {
            layout["active_tab_id"] == work && layout["tabs"][0]["focused_pane_id"] == pane
        })
    };
    // The panes meet at layout column 38. Column 54 is right of that on a bare terminal, but the
    // sidebar moves the same column back into the left pane.
    bare.click(54, 10);
    focused(2);
    sidebar.click(54, 10);
    focused(1);
    sidebar.click(80, 10);
    focused(2);
    bar.click(10, 10);
    focused(1);

    // Each tab list answers its own client's clicks.
    // The active tab lists its two panes, so the next tab is in the fourth row.
    sidebar.click(4, 3);
    wait_for_layout(&runtime, &config, &session, "logs by sidebar", |layout| {
        layout["active_tab_id"] == logs
    });
    bar.click(3, 29);
    wait_for_layout(&runtime, &config, &session, "work by tab bar", |layout| {
        layout["active_tab_id"] == work
    });
    // The same cells are plain pane or empty space where there is no tab list.
    bare.click(60, 10);
    focused(2);
    bare.click(4, 1);
    focused(1);
    bare.click(3, 29);
    bare.click(60, 10);
    focused(2);

    // `C-b T` on a client with its own view changes that client only.
    sidebar.send(b"\x02T");
    sidebar.wait_for("the sidebar on the right", |screen| {
        row_text(screen, 0).starts_with('┌') && screen.visible_text(0).contains("logs")
    });
    sidebar.click(54, 10);
    focused(2);
    sidebar.click(10, 10);
    focused(1);
    // On a client without one it changes the session's view, which is only that client's here.
    bar.send(b"\x02T");
    bar.wait_for("the tab bar in the first row", |screen| {
        row_text(screen, 0).contains("logs") && row_text(screen, 1).starts_with('┌')
    });
    bar.click(60, 11);
    focused(2);
    assert!(!bare.screen_text().contains("logs"));

    // Without the others, the bare client gets the whole terminal.
    drop(bar);
    drop(sidebar);
    let layout = wait_for_layout(&runtime, &config, &session, "the full area", |layout| {
        layout["area"]["width"] == 100 && layout["area"]["height"] == 30
    });
    assert_eq!(layout["area"]["x"], 0);
}

/// The TUI's own ways to rename and move a tab report the same events as automation does.
#[test]
fn keys_rename_and_move_tabs() {
    let directory = temporary_runtime("vvmk-");
    let runtime = directory.path().to_path_buf();
    let config = write_echo_session(&runtime, "");
    let session = unique("keys");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    json(message(&runtime, &config, &session, &["new-tab"]));
    let tab_ids = || {
        layout(&runtime, &config, &session)["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| tab["tab_id"].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    let before = tab_ids();
    let mut client = Client::attach(&runtime, &session, 90, 20, "", &[]);
    client.wait_for_text("READY");

    client.send(b"\x02,");
    client.wait_for_text("rename tab");
    client.send(b"typed\r");
    client.wait_for_text("typed");
    let mut events = common::vvmux_command(&runtime)
        .args(["msg", "-t", &session, "subscribe", "--after", "0"])
        .args(["--name", "tab.renamed"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = events.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let _ = sender.send(std::io::BufReader::new(stdout).lines().next());
    });
    let line = receiver.recv_timeout(Duration::from_secs(20));
    let _ = events.kill();
    let _ = events.wait();
    let event: Value = serde_json::from_str(&line.unwrap().unwrap().unwrap()).unwrap();
    assert_eq!(event["payload"]["tab_name"], "typed", "{event}");

    let swapped = [before[1], before[0]];
    for (keys, expected) in [
        (b"\x02<", &swapped[..]),
        (b"\x02>", before.as_slice()),
        // Past the end it wraps around.
        (b"\x02>", &swapped[..]),
    ] {
        client.send(keys);
        let deadline = Instant::now() + Duration::from_secs(20);
        while tab_ids() != expected {
            assert!(
                Instant::now() < deadline,
                "{keys:?} did not lead to {expected:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// An in-process outer Vivid presenter standing in for one client's Vivido window.
struct OuterWindow {
    host: VirtualVivid,
    environment: Vec<(String, String)>,
}

impl OuterWindow {
    const PANE: u64 = 1;

    fn start(columns: u16, rows: u16) -> Self {
        Self::with_credit(columns, rows, true)
    }

    fn with_credit(columns: u16, rows: u16, return_credit: bool) -> Self {
        let listener = SocketListener::bind("tcp:127.0.0.1:0").unwrap();
        let endpoint = listener.endpoint();
        let config = PresenterConfig::terminal(MediaConfig::default());
        let host = if return_credit {
            VirtualVivid::start_configured_eventless(listener, config)
        } else {
            // Leave deliveries unconsumed: after the initial body this viewer withholds credit.
            VirtualVivid::start_configured(listener, config, None)
        }
        .unwrap();
        host.update_metrics(Self::PANE, columns, rows, (8, 16));
        let secret = host.issue_pane_capability(Self::PANE).unwrap();
        let environment = vec![
            ("VIVID_ENDPOINT_CONTROL".to_owned(), endpoint.clone()),
            ("VIVID_ENDPOINT_REALTIME".to_owned(), endpoint.clone()),
            ("VIVID_ENDPOINT_BULK".to_owned(), endpoint),
            ("VIVID_ROOT_SECRET".to_owned(), secret),
        ];
        Self { host, environment }
    }

    fn tracks(&self) -> usize {
        self.host.pane_media_summary(Self::PANE).tracks.len()
    }

    /// The cell where the pane's one picture starts, once there is exactly one.
    fn picture_cell(&self) -> Option<(i64, i64)> {
        const CELL: i64 = 1 << 32;
        let layers = self.host.capture_pane(Self::PANE, 0).layers;
        let [layer] = layers.as_slice() else {
            return None;
        };
        Some((layer.x / CELL, layer.y / CELL))
    }

    fn raster_colors(&self) -> Vec<u8> {
        let mut colors = self
            .host
            .capture_pane(Self::PANE, 0)
            .layers
            .into_iter()
            .filter_map(|layer| match layer.content {
                vivid_sdk::presenter::CaptureContent::Raster(raster) => Some(raster.pixels[0]),
                vivid_sdk::presenter::CaptureContent::EncodedImage(_) => None,
            })
            .collect::<Vec<_>>();
        colors.sort_unstable();
        colors
    }
}

#[test]
#[ignore = "re-executed inside a pane by shared_rasters_recover_independently_of_playback_and_other_owners"]
fn raster_producer_child() {
    use vivid_protocol::messages::LaneClass;
    use vivid_sdk::{
        MILESTONE_OUTPUT_READY, ProducerConfig, RequestMetadata, SLOT_RASTER, Session, SlotBinding,
        SurfaceBuilder, TEXT_LAYER_BETWEEN_BACKGROUND_AND_GLYPH, TrackBuilder, TrackMode,
    };
    let Ok(directory) = std::env::var("VVMUX_TEST_COMMANDS") else {
        return;
    };
    let directory = PathBuf::from(directory);
    let metadata = RequestMetadata::default();
    let mut producers = Vec::new();
    for color in [10_u8, 20] {
        let mut session = Session::connect(ProducerConfig::default()).unwrap();
        let definition = SurfaceBuilder::new(&session, 2, 2)
            .unwrap()
            .build()
            .unwrap();
        let surface = session.create_surface(definition, &metadata).unwrap();
        let node = session.allocate_id().unwrap();
        session
            .place_terminal_surface(
                &surface,
                node,
                0,
                0,
                2_i64 << 32,
                2_i64 << 32,
                TEXT_LAYER_BETWEEN_BACKGROUND_AND_GLYPH,
            )
            .unwrap();
        let config = TrackBuilder::new(&surface, SLOT_RASTER, TrackMode::Live, LaneClass::Bulk)
            .raster(2, 2)
            .unwrap()
            .raster_deltas(4, false)
            .build(
                &session.info().resource_contract,
                session.allocate_id().unwrap(),
            )
            .unwrap();
        let track = session.create_track(config, &metadata).unwrap();
        let channel = session.open_track_channel(&track).unwrap();
        channel.send_raster(0, 1, &[color; 16], false).unwrap();
        session
            .wait_track(
                &track,
                vivid_sdk::TrackWaitCondition::MilestoneSet,
                Some(MILESTONE_OUTPUT_READY),
                5_000_000,
            )
            .unwrap();
        session
            .activate_tracks(
                &surface,
                &[SlotBinding {
                    slot: SLOT_RASTER,
                    track_id: track.id(),
                    expected_channel_generation: track.channel_generation(),
                    required_milestone: MILESTONE_OUTPUT_READY,
                }],
                &metadata,
            )
            .unwrap();
        if color == 10 {
            for (slot, mode) in [(2, TrackMode::Live), (2, TrackMode::Timed)] {
                let mut config = TrackBuilder::new(&surface, slot, mode, LaneClass::Realtime)
                    .audio(48_000, 2)
                    .build(
                        &session.info().resource_contract,
                        session.allocate_id().unwrap(),
                    )
                    .unwrap();
                config.kind = vivid_protocol::track::KindConfiguration::Audio(
                    vivid_protocol::track::AudioConfiguration {
                        codec: "pcm_s16le".into(),
                        packetization: "pcm-packet-v1".into(),
                        extradata: Vec::new(),
                        sample_rate: 48_000,
                        channels: 2,
                        channel_mask: 3,
                        maximum_access_unit_bytes: 1024,
                        codec_string: None,
                    },
                );
                session.create_track(config, &metadata).unwrap();
            }
            for mode in [TrackMode::Live, TrackMode::Timed] {
                let config = TrackBuilder::new(&surface, 1, mode, LaneClass::Realtime)
                    .video(2, 2, "h264")
                    .build(
                        &session.info().resource_contract,
                        session.allocate_id().unwrap(),
                    )
                    .unwrap();
                session.create_track(config, &metadata).unwrap();
            }
        }
        producers.push(Some((session, surface, node, channel)));
    }
    println!("RASTERS-READY");
    if directory.join("preview-soak").exists() {
        let (_, _, _, channel) = producers[0].as_ref().unwrap();
        let until = Instant::now() + Duration::from_mins(5);
        let mut last = 1;
        while Instant::now() < until {
            let next = fs::read_to_string(directory.join("next-frame"))
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(last);
            if next > last {
                channel
                    .send_raster(0, next, &[next.to_le_bytes()[0]; 16], false)
                    .unwrap();
                last = next;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        return;
    }
    let deadline = Instant::now() + Duration::from_mins(1);
    let mut updated = [false; 2];
    let mut after_close = false;
    while Instant::now() < deadline {
        for (index, color) in [(0, 11_u8), (1, 21)] {
            if !updated[index] && directory.join(format!("update-{index}")).exists() {
                let (_, _, _, channel) = producers[index].as_ref().unwrap();
                channel
                    .send_raster_delta(
                        0,
                        2,
                        1,
                        0,
                        0,
                        &[vivid_protocol::media::RasterDeltaOperation::Overwrite {
                            x: 0,
                            y: 0,
                            width: 1,
                            height: 1,
                            rgba: &[color; 4],
                        }],
                        false,
                    )
                    .unwrap();
                updated[index] = true;
                println!("UPDATED-{index}");
            }
        }
        if directory.join("close-0").exists()
            && let Some((mut session, surface, node, channel)) = producers[0].take()
        {
            channel.close().unwrap();
            session
                .delete_node(surface.context_id(), node, &metadata)
                .unwrap();
            session.destroy_surface(&surface, &metadata).unwrap();
            session.close().unwrap();
        }
        if !after_close && directory.join("after-close").exists() {
            use vivid_protocol::cbor::Value;
            let (session, surface, node, channel) = producers[1].as_mut().unwrap();
            channel
                .send_raster_delta(
                    0,
                    3,
                    2,
                    0,
                    0,
                    &[vivid_protocol::media::RasterDeltaOperation::Overwrite {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                        rgba: &[22; 4],
                    }],
                    false,
                )
                .unwrap();
            session
                .update_node(
                    &vivid_protocol::scene::SceneNode {
                        owning_context_id: surface.context_id(),
                        node_id: *node,
                        surface_context_id: surface.context_id(),
                        surface_id: surface.id(),
                        geometry: vec![
                            (0, Value::Unsigned(1)),
                            (1, Value::Unsigned(0)),
                            (2, Value::Unsigned(0)),
                            (3, Value::Unsigned(2_u64 << 32)),
                            (4, Value::Unsigned(2_u64 << 32)),
                            (5, Value::Unsigned(1)),
                        ],
                        fit: vivid_protocol::scene::Fit::Contain,
                        linear_sampling: true,
                        z_index: 1,
                        visible: true,
                        opacity: u16::MAX,
                        clip: None,
                    },
                    &metadata,
                )
                .unwrap();
            after_close = true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for_colors(window: &OuterWindow, expected: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while window.raster_colors() != expected {
        assert!(
            Instant::now() < deadline,
            "expected {expected:?}, got {:?}",
            window.raster_colors()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn shared_rasters_recover_independently_of_playback_and_other_owners() {
    let directory = temporary_runtime("vvmr-");
    let runtime = directory.path().to_path_buf();
    let config = runtime.join("config.toml");
    fs::write(
        &config,
        "[general]\nshell = \"/bin/sh\"\nrender_interval_ms = 1\n",
    )
    .unwrap();
    let session = unique("rasters");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    let primary = OuterWindow::start(100, 30);
    let shared = OuterWindow::start(100, 30);
    let _primary = Client::attach(&runtime, &session, 100, 30, "", &primary.environment);
    let listing = wait_for_clients(&runtime, &config, &session, "presenter", |listing| {
        !listing["presenter_client_id"].is_null()
    });
    let primary_id = listing["presenter_client_id"].as_u64().unwrap();
    let _shared = Client::attach(&runtime, &session, 100, 30, "-r", &shared.environment);
    let stalled = OuterWindow::with_credit(100, 30, false);
    let stalled_client = Client::attach(&runtime, &session, 100, 30, "-r", &stalled.environment);
    let executable = std::env::current_exe().unwrap();
    let command = format!(
        "VVMUX_TEST_COMMANDS='{}' '{}' --exact multi_client::raster_producer_child --ignored --nocapture",
        runtime.display(),
        executable.display()
    );
    let opened = json(message(
        &runtime,
        &config,
        &session,
        &["run", &command, "--hold", "--pane-id", "1"],
    ));
    let producer_pane = opened["pane_id"].as_u64().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !pane_text(&runtime, &config, &session, &producer_pane).contains("RASTERS-READY") {
        assert!(
            Instant::now() < deadline,
            "producer failed: {}",
            pane_text(&runtime, &config, &session, &producer_pane)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    wait_for_colors(&primary, &[10, 20]);
    wait_for_colors(&shared, &[10, 20]);
    wait_for_colors(&stalled, &[10, 20]);
    assert_eq!(
        shared.tracks(),
        2,
        "live and timed audio must not reach viewers"
    );
    fs::write(runtime.join("update-0"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !pane_text(&runtime, &config, &session, &producer_pane).contains("UPDATED-0") {
        assert!(
            Instant::now() < deadline,
            "update failed: {}",
            pane_text(&runtime, &config, &session, &producer_pane)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    wait_for_colors(&primary, &[11, 20]);
    wait_for_colors(&shared, &[11, 20]);
    assert_eq!(
        stalled.raster_colors(),
        vec![10, 20],
        "stalled viewer unexpectedly returned credit"
    );
    drop(stalled_client);
    assert!(
        message(
            &runtime,
            &config,
            &session,
            &["detach-client", "--client-id", &primary_id.to_string()]
        )
        .status
        .success()
    );
    wait_for_clients(
        &runtime,
        &config,
        &session,
        "no playback presenter",
        |listing| client_ids(listing).len() == 1 && listing["presenter_client_id"].is_null(),
    );
    fs::write(runtime.join("update-1"), "").unwrap();
    wait_for_colors(&shared, &[11, 21]);
    fs::write(runtime.join("close-0"), "").unwrap();
    wait_for_colors(&shared, &[21]);
    fs::write(runtime.join("after-close"), "").unwrap();
    wait_for_colors(&shared, &[22]);
    let late = OuterWindow::start(100, 30);
    let _late = Client::attach(&runtime, &session, 100, 30, "-r", &late.environment);
    wait_for_colors(&late, &[22]);
    let text = OuterWindow::start(100, 30);
    let text_client = Client::attach(&runtime, &session, 100, 30, "--no-media", &text.environment);
    wait_for_clients(&runtime, &config, &session, "text opt-out", |listing| {
        client_ids(listing).len() == 3
    });
    assert_eq!(text.tracks(), 0);
    text_client.send(b"\x02M");
    wait_for_colors(&text, &[22]);
}

#[test]
fn retained_images_reach_all_clients_across_claim_and_detach() {
    let directory = temporary_runtime("vvmm-");
    let runtime = directory.path().to_path_buf();
    let config = runtime.join("config.toml");
    fs::write(
        &config,
        "[general]\nshell = \"/bin/sh\"\nrender_interval_ms = 1\n",
    )
    .unwrap();
    let session = unique("media");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };

    let local = OuterWindow::start(100, 30);
    let remote = OuterWindow::start(100, 30);
    let _presenter = Client::attach(&runtime, &session, 100, 30, "", &local.environment);
    let listing = wait_for_clients(&runtime, &config, &session, "the presenter", |listing| {
        !listing["presenter_client_id"].is_null()
    });
    let presenter_id = listing["presenter_client_id"].as_u64().unwrap();
    // A second Vivid-capable client shares retained content without claiming playback.
    let mut viewer = Client::attach(&runtime, &session, 100, 30, "", &remote.environment);
    viewer.wait_for("the viewer's alternate screen", |screen| {
        screen.alternate_screen()
    });
    let listing = wait_for_clients(&runtime, &config, &session, "the viewer", |listing| {
        client_ids(listing).len() == 2
    });
    assert_eq!(listing["presenter_client_id"], presenter_id, "{listing}");
    let viewer_id = *client_ids(&listing)
        .iter()
        .find(|id| **id != presenter_id)
        .unwrap();

    let executable = std::env::current_exe().unwrap();
    let program = format!("'{}'", executable.to_str().unwrap().replace('\'', r"'\''"));
    let command = format!(
        "{IMAGE_PRODUCER_ENV}=1 {program} --exact multi_client::image_producer_child --ignored --nocapture"
    );
    let opened = json(message(
        &runtime,
        &config,
        &session,
        &["run", &command, "--hold", "--pane-id", "1"],
    ));
    let producer_pane = opened["pane_id"].as_u64().unwrap().to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pane_text(&runtime, &config, &session, &producer_pane).contains(SHOWN) {
        assert!(
            Instant::now() < deadline,
            "the producer never showed its image"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // Both attachments receive the image.
    let deadline = Instant::now() + Duration::from_secs(20);
    while local.tracks() == 0 || remote.tracks() == 0 {
        assert!(
            Instant::now() < deadline,
            "both clients must receive the image"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Claiming playback must leave retained content on both clients.
    viewer.send(b"\x02M");
    let deadline = Instant::now() + Duration::from_secs(20);
    while remote.tracks() == 0 || local.tracks() == 0 {
        assert!(
            Instant::now() < deadline,
            "the claim did not move the media: local={} remote={}",
            local.tracks(),
            remote.tracks()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let listing = wait_for_clients(&runtime, &config, &session, "playback claim", |listing| {
        listing["presenter_client_id"] == viewer_id
    });
    assert_eq!(listing["presenter_client_id"], viewer_id, "{listing}");
    assert_eq!(
        client_ids(&listing).into_iter().collect::<HashSet<_>>(),
        HashSet::from([presenter_id, viewer_id]),
        "the demoted presenter must stay attached"
    );
    assert!(
        message(
            &runtime,
            &config,
            &session,
            &["detach-client", "--client-id", &viewer_id.to_string()]
        )
        .status
        .success()
    );
    wait_for_clients(
        &runtime,
        &config,
        &session,
        "playback owner detached",
        |listing| {
            client_ids(listing) == vec![presenter_id] && listing["presenter_client_id"].is_null()
        },
    );
    assert!(local.tracks() > 0, "remaining viewer lost its image");
    let late = OuterWindow::start(100, 30);
    let _late = Client::attach(&runtime, &session, 100, 30, "-r", &late.environment);
    let deadline = Instant::now() + Duration::from_secs(20);
    while late.tracks() == 0 {
        assert!(
            Instant::now() < deadline,
            "late viewer missed retained image"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A picture stays on its pane when clients put their tab lists in different places.
#[test]
fn a_shared_picture_follows_each_clients_own_tab_list() {
    let directory = temporary_runtime("vvmp-");
    let runtime = directory.path().to_path_buf();
    let config = runtime.join("config.toml");
    fs::write(
        &config,
        "[general]\nshell = \"/bin/sh\"\nrender_interval_ms = 1\nwindow_size = \"smallest\"\n",
    )
    .unwrap();
    let session = unique("placed");
    create_detached(&runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.clone(),
        name: session.clone(),
    };
    let presenting = OuterWindow::start(100, 30);
    let sharing = OuterWindow::start(100, 30);
    let presenter = Client::attach(&runtime, &session, 100, 30, "", &presenting.environment);
    wait_for_clients(&runtime, &config, &session, "the presenter", |listing| {
        !listing["presenter_client_id"].is_null()
    });
    let viewer = Client::attach(
        &runtime,
        &session,
        100,
        30,
        "--tab-view left",
        &sharing.environment,
    );
    wait_for_layout(&runtime, &config, &session, "the shared area", |layout| {
        layout["area"]["width"] == 76 && layout["area"]["x"] == 0
    });

    let executable = std::env::current_exe().unwrap();
    let program = format!("'{}'", executable.to_str().unwrap().replace('\'', r"'\''"));
    let command = format!(
        "{IMAGE_PRODUCER_ENV}=1 {program} --exact multi_client::image_producer_child --ignored --nocapture"
    );
    json(message(
        &runtime,
        &config,
        &session,
        &["run", &command, "--hold", "--pane-id", "1"],
    ));
    // How many columns right of the presenter's picture the viewer's is.
    let apart = |expected: (i64, i64), what: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let cells = (presenting.picture_cell(), sharing.picture_cell());
            if let (Some(left), Some(right)) = cells
                && (right.0 - left.0, right.1 - left.1) == expected
            {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {cells:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    apart((24, 0), "the viewer's sidebar did not move its picture");
    // The panes keep their size here, so only the viewer's own placement changes.
    viewer.send(b"\x02T");
    apart(
        (0, 0),
        "the picture did not follow the sidebar to the right",
    );
    // The presenter follows the session's view: its bar moves to the top, and its panes down.
    presenter.send(b"\x02T");
    apart(
        (0, -1),
        "the presenter's picture did not follow its tab bar",
    );
}

#[test]
fn attached_pixel_path_delivers_exact_sgr_bytes_before_render_confirmation() {
    let directory = temporary_runtime("vvmp-");
    let runtime = directory.path();
    let config = write_echo_session(runtime, "");
    fs::write(
        runtime.join("fixture-shell"),
        r"#!/usr/bin/env python3
import os,tty
tty.setraw(0)
os.write(1,b'\x1b[?1016hREADY\r\n')
pending = b''
while True:
    part = os.read(0, 1)
    if not part: break
    pending += part
    if part in (b'm',b'M'):
        os.write(1,pending.hex().encode() + b'\r\n')
        pending=b''
",
    )
    .unwrap();
    let session = unique("pixel");
    create_detached(runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.to_path_buf(),
        name: session.clone(),
    };
    let mut client =
        Client::attach_with_cell_size(runtime, &session, 90, 20, "", &[], Some((8, 16)));
    client.wait_for_text("READY");
    assert!(
        message(
            runtime,
            &config,
            &session,
            &["action", "enter-copy-mode", "--pane-id", "1"]
        )
        .status
        .success()
    );
    client.send(b"gg0v3l");
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        let selection = json(message(
            runtime,
            &config,
            &session,
            &["get-selection", "--pane-id", "1"],
        ));
        if selection["text"] == "READ" {
            break;
        }
        assert!(
            Instant::now() < end,
            "missing active selection: {selection}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    client.send(b"q");
    let result = json(message(
        runtime,
        &config,
        &session,
        &[
            "mouse",
            "path",
            "--point",
            "3,5px",
            "--point",
            "5,7px",
            "--point",
            "7,9px",
            "--duration",
            "100ms",
            "--timeout",
            "5s",
            "--wait-rendered",
            "--pane-id",
            "1",
        ],
    ));
    assert!(
        result["rendered_session_sequence"].as_u64().unwrap()
            > result["before_session_sequence"].as_u64().unwrap()
    );
    assert_eq!(result["events"], 3);
    for report in [
        b"\x1b[<0;4;6M".as_slice(),
        b"\x1b[<32;6;8M",
        b"\x1b[<0;8;10m",
    ] {
        json(message(
            runtime,
            &config,
            &session,
            &[
                "wait",
                "output",
                &hex::encode(report),
                "--timeout",
                "3s",
                "--pane-id",
                "1",
            ],
        ));
    }
}

/// Keep a real foreground client and its accepting outer presenter alive for a product fixture.
pub(super) struct AttachedPluginViewer {
    _client: Client,
    outer: OuterWindow,
}

impl AttachedPluginViewer {
    pub(super) fn new(runtime: &Path, session: &str) -> Self {
        let outer = OuterWindow::start(100, 30);
        let client = Client::attach(runtime, session, 100, 30, "", &outer.environment);
        Self {
            _client: client,
            outer,
        }
    }

    pub(super) fn tracks(&self) -> usize {
        self.outer.tracks()
    }
}

/// Run explicitly with `cargo test --test integration plugin_preview_soak -- --ignored --nocapture`.
#[test]
#[ignore = "manual plugin preview soak with a real attached client, PTY and outer presenter"]
fn plugin_preview_soak() {
    let directory = temporary_runtime("vpps-");
    let runtime = directory.path();
    fs::write(runtime.join("preview-soak"), "").unwrap();
    let config = runtime.join("config.toml");
    fs::write(
        &config,
        "[general]\nshell='/bin/sh'\nrender_interval_ms=1\n[plugins]\nenabled=true\n",
    )
    .unwrap();
    let session = unique("preview");
    create_detached(runtime, &config, &session);
    let _guard = SessionGuard {
        runtime: runtime.to_path_buf(),
        name: session.clone(),
    };
    let outer = OuterWindow::start(100, 30);
    let _client = Client::attach(runtime, &session, 100, 30, "", &outer.environment);
    wait_for_clients(runtime, &config, &session, "presenter", |listing| {
        !listing["presenter_client_id"].is_null()
    });
    let command = format!(
        "VVMUX_TEST_COMMANDS='{}' '{}' --exact multi_client::raster_producer_child --ignored --nocapture",
        runtime.display(),
        std::env::current_exe().unwrap().display()
    );
    let opened = json(message(
        runtime,
        &config,
        &session,
        &["run", &command, "--hold", "--pane-id", "1"],
    ));
    let pane = opened["pane_id"].as_u64().unwrap();
    wait_for_colors(&outer, &[10, 20]);
    let driver =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin_preview_soak.py");
    let status = std::process::Command::new("python3")
        .arg(driver)
        .arg(env!("CARGO_BIN_EXE_vvmux"))
        .arg(runtime)
        .arg(&config)
        .arg(&session)
        .arg(pane.to_string())
        .status()
        .unwrap();
    assert!(status.success(), "plugin preview soak failed: {status}");
}
