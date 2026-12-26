#![cfg(unix)]

//! The automation contract a caller reads before it acts: what `capabilities` promises, what a
//! pane inherits, and what a subscriber can replay.
//!
//! These run against a real detached session rather than against the tables directly. The unit
//! tests already prove `METHOD_CAPABILITIES` agrees with the wire enum; what they cannot prove is
//! that a live server serves it, that a pane's environment is what the launcher intended, or that
//! an event survives into the journal a subscriber replays from.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

struct SessionGuard {
    binary: &'static str,
    name: String,
    runtime: PathBuf,
    state: PathBuf,
    config_home: PathBuf,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = Command::new(self.binary)
            .args(["kill-session", "--target", &self.name])
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .output();
    }
}

struct Fixture {
    binary: &'static str,
    name: String,
    runtime: PathBuf,
    state: PathBuf,
    config_home: PathBuf,
    _guard: SessionGuard,
    directory: tempfile::TempDir,
}

impl Fixture {
    /// A detached session whose daemon was started with an outer Vivido identity in scope.
    ///
    /// The identity is set deliberately: the scrub is only observable if there was something to
    /// scrub, and a fixture that never sets it would pass no matter what the launcher did.
    fn start(label: &str) -> Self {
        let binary = env!("CARGO_BIN_EXE_vvmux");
        let directory = tempfile::Builder::new()
            .prefix("vvmux-contract-")
            .tempdir_in("/tmp")
            .unwrap();
        let runtime = directory.path().join("runtime");
        let state = directory.path().join("state");
        let config_home = directory.path().join("config-home");
        private_directory(&runtime);
        private_directory(&state);
        private_directory(&config_home);
        let shell = directory.path().join("sh");
        fs::write(
            &shell,
            // `-c` has to work: vvmux runs `run` and `submit` commands through this shell, and a
            // fixture that swallowed them would make every test below wait for output that was
            // never going to arrive.
            br#"#!/bin/sh
if [ "$1" = "-c" ]; then
    shift
    exec /bin/sh -c "$@"
fi
printf 'ENV pane=[%s] socket=[%s] window=[%s] session=[%s]\n' \
    "$VVMUX_PANE_ID" "$VIVIDO_SOCKET" "$VIVIDO_WINDOW_ID" "$VIVIDO_SESSION"
exec /bin/sh
"#,
        )
        .unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();

        let config = directory.path().join("vvmux.toml");
        fs::write(
            &config,
            format!(
                // Plugins off: `subscribe` and `session.started` are session facts, so they must
                // hold with the plugin system out of the picture entirely.
                "[general]\nshell = {}\nrender_interval_ms = 1\n[plugins]\nenabled = false\n",
                serde_json::to_string(shell.to_str().unwrap()).unwrap()
            ),
        )
        .unwrap();

        let name = format!("contract-{label}-{}", std::process::id());
        let created = Command::new(binary)
            .args([
                "--config",
                config.to_str().unwrap(),
                "new",
                "-s",
                &name,
                "-d",
            ])
            .env("VIVIDO_SOCKET", "/tmp/does-not-exist-vivido.sock")
            .env("VIVIDO_WINDOW_ID", "4242")
            .env("VIVIDO_SESSION", "outer-window")
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_STATE_HOME", &state)
            .env("XDG_CONFIG_HOME", &config_home)
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "session did not start: {}",
            String::from_utf8_lossy(&created.stderr)
        );

        let fixture = Fixture {
            binary,
            name: name.clone(),
            runtime: runtime.clone(),
            state: state.clone(),
            config_home: config_home.clone(),
            _guard: SessionGuard {
                binary,
                name,
                runtime,
                state,
                config_home,
            },
            directory,
        };
        let ready = fixture.msg(&[
            "wait",
            "text",
            "ENV pane=",
            "--pane-id",
            "1",
            "--timeout",
            "5s",
        ]);
        assert!(
            ready.status.success(),
            "pane never printed its environment: {}",
            String::from_utf8_lossy(&ready.stderr)
        );
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(self.binary);
        command
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_CONFIG_HOME", &self.config_home);
        command
    }

    fn msg(&self, arguments: &[&str]) -> Output {
        self.command()
            .args(["msg", "--target", &self.name])
            .args(arguments)
            .output()
            .unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.msg(arguments);
        assert!(
            output.status.success(),
            "{arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{arguments:?} returned invalid JSON ({error}): {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    }
}

/// A running `msg subscribe`, read on a worker so that a missing record fails instead of hanging.
struct Subscriber {
    child: std::process::Child,
    records: std::sync::mpsc::Receiver<Value>,
}

impl Subscriber {
    /// Subscribe to `names` and wait until the session has admitted the subscription.
    fn start(fixture: &Fixture, names: &[&str]) -> Self {
        use std::io::BufRead as _;
        let mut arguments = vec!["subscribe", "--ready"];
        for name in names {
            arguments.extend(["--name", name]);
        }
        let mut child = fixture
            .command()
            .args(["msg", "--target", &fixture.name])
            .args(arguments)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, records) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if sender.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        let subscriber = Self { child, records };
        let ready = subscriber.next();
        assert_eq!(ready["type"], "ready");
        assert_eq!(
            ready["session_instance"],
            fixture.json(&["layout"])["session_instance"]
        );
        assert!(ready["latest_sequence"].is_u64());
        subscriber
    }

    fn next(&self) -> Value {
        self.records
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("no record arrived within 10s")
    }

    /// The payload of the next `name` event, passing over other events.
    fn wait_for(&self, name: &str) -> Value {
        loop {
            let record = self.next();
            assert_eq!(record["type"], "event", "waiting for {name}: {record}");
            if record["name"] == name {
                return record["payload"].clone();
            }
        }
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn private_directory(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn nonreading_client_cannot_block_session_automation() {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;
    use std::time::Duration;

    let fixture = Fixture::start("backpressure");
    let socket = fs::read_dir(fixture.runtime.join("vvmux"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("session-")
                && path
                    .extension()
                    .is_some_and(|extension| extension == "sock")
        })
        .unwrap();
    let mut stalled = UnixStream::connect(socket).unwrap();
    stalled
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut preface = *b"VVMX\0\x14\x01\0\0\x10\0\0";
    stalled.write_all(&preface).unwrap();
    stalled.read_exact(&mut preface).unwrap();
    assert_eq!(&preface[..4], b"VVMX");
    // Each Ping generates a Pong on the same actor. This exceeds the socket's capacity
    // while this client deliberately never reads any responses.
    let mut sender = stalled.try_clone().unwrap();
    let flood = std::thread::spawn(move || {
        for sequence in 0_u64..100_000 {
            let mut record = Vec::with_capacity(22);
            record.extend_from_slice(&sequence.to_be_bytes());
            record.extend_from_slice(&1_u16.to_be_bytes());
            record.extend_from_slice(&0_u16.to_be_bytes());
            record.extend_from_slice(&6_u32.to_be_bytes());
            record.extend_from_slice(b"\"Ping\"");
            if sender.write_all(&record).is_err() {
                break;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(250));
    let mut command = fixture.command();
    command.args(["msg", "--target", &fixture.name, "capabilities"]);
    let (done, completed) = mpsc::channel();
    let inspect = std::thread::spawn(move || {
        let _ = done.send(command.output());
    });
    let response = completed.recv_timeout(Duration::from_secs(3));
    // Always unblock the old implementation before asserting, so failure cleans up.
    let _ = stalled.shutdown(Shutdown::Both);
    flood.join().unwrap();
    inspect.join().unwrap();
    let response = response
        .expect("nonreading client blocked the session actor")
        .unwrap();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    assert!(serde_json::from_slice::<Value>(&response.stdout).unwrap()["methods"].is_array());
}

#[test]
fn capabilities_classify_every_advertised_method() {
    let fixture = Fixture::start("capabilities");
    let capabilities = fixture.json(&["capabilities"]);

    let methods = capabilities["methods"].as_array().unwrap();
    let classified = capabilities["method_capabilities"].as_array().unwrap();
    assert_eq!(
        methods.len(),
        classified.len(),
        "every advertised method must carry a class"
    );

    // The two the hand-written list got wrong: a CLI spelling that was never on the wire, and a
    // method that was served but never advertised.
    assert!(methods.iter().any(|method| method == "session_snapshot"));
    assert!(methods.iter().any(|method| method == "plugin"));
    assert!(
        !methods.iter().any(|method| method == "snapshot"),
        "`snapshot` is the CLI spelling, not a wire method"
    );

    let entry = |name: &str| {
        classified
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not advertised"))
            .clone()
    };
    // The distinction the whole table exists to serve: a read-only pass may run this one and must
    // skip that one.
    assert_eq!(entry("get_text")["class"], "observe");
    assert_eq!(entry("get_text")["mutating"], false);
    assert_eq!(entry("typing")["class"], "input");
    assert_eq!(entry("typing")["mutating"], true);
    assert_eq!(entry("close_pane")["class"], "pane");
    assert_eq!(entry("reload_config")["class"], "config");
    // Observation in intent, but it scrolls the agent's viewport to get there.
    assert_eq!(entry("agent_read")["mutating"], true);
    for classified_entry in classified {
        assert_eq!(
            classified_entry["mutating"],
            Value::Bool(classified_entry["class"] != "observe"),
            "{classified_entry} disagrees with its own class"
        );
    }

    let codes = capabilities["error_codes"].as_array().unwrap();
    assert!(codes.iter().any(|code| code == "pane_not_found"));
    assert!(codes.iter().any(|code| code == "invalid_params"));

    let events = capabilities["event_kinds"].as_array().unwrap();
    assert!(events.iter().any(|event| event == "session.started"));
    assert!(events.iter().any(|event| event == "agent.status_changed"));
    // Advertised even though this session runs with plugins disabled: the name is part of the
    // protocol, and whether a plugin is installed to emit it is a separate question.
    assert!(events.iter().any(|event| event == "plugin.job_completed"));
}

#[test]
fn get_config_reports_the_configuration_in_force() {
    let fixture = Fixture::start("get-config");
    let effective = fixture.json(&["get-config"]);

    assert!(
        effective["path"]
            .as_str()
            .is_some_and(|path| path.ends_with("vvmux.toml")),
        "get-config must name the file it resolved: {effective}"
    );
    // What this session is running with, which is the question `reload-config` cannot answer.
    assert_eq!(effective["config"]["plugins"]["enabled"], false);
    assert_eq!(effective["config"]["general"]["render_interval_ms"], 1);
    // Defaults are reported too: a caller asking what is in force wants the whole answer, not only
    // the keys the file happened to name.
    assert!(effective["config"]["session"]["auto_snapshot"].is_boolean());
    assert!(effective["config"]["panes"].is_object());
}

#[test]
fn session_started_replays_without_plugins() {
    let fixture = Fixture::start("started");

    // Replay from the beginning rather than waiting for a live event: `session.started` fires once,
    // before any subscriber can exist, so the journal is the only place it can be observed.
    let mut streaming = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "subscribe",
            "--after",
            "0",
            "--name",
            "session.started",
        ])
        .stdout(Stdio::piped())
        // The subscriber is killed below, which closes its socket mid-read.
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Read on a worker with a deadline. A regression here means the event is never published, and
    // a blocking read would hang the suite instead of reporting that.
    let (sender, receiver) = std::sync::mpsc::channel();
    let stdout = streaming.stdout.take().unwrap();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let mut lines = std::io::BufReader::new(stdout).lines();
        let _ = sender.send(lines.next().and_then(Result::ok));
    });
    let line = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("no session.started event was replayed within 10s")
        .expect("the subscriber closed without emitting an event");
    let _ = streaming.kill();
    let _ = streaming.wait();
    let event: Value = serde_json::from_str(&line).unwrap();

    assert_eq!(event["type"], "event");
    assert_eq!(event["name"], "session.started");
    assert_eq!(
        event["payload"]["restored"], false,
        "a freshly created session did not come from a snapshot"
    );
}

#[test]
fn panes_do_not_inherit_the_outer_vivido_identity() {
    let fixture = Fixture::start("scrub");
    // `get-text` prints terminal text, not JSON.
    let output = fixture.msg(&["get-text", "--pane-id", "1", "--source", "recent"]);
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout).into_owned();

    // The daemon was started with all three set, and the pane must have seen none of them: they
    // name the Vivido window that launched the daemon, which the daemon outlives. A pane agent
    // acting on a stale `VIVIDO_SOCKET` would drive somebody else's terminal.
    assert!(
        printed.contains("socket=[] window=[] session=[]"),
        "pane inherited an outer Vivido identity: {printed}"
    );
    // Guards against a vacuous pass: the pane environment is otherwise populated, so the empty
    // fields above are the scrub rather than a shell that saw no environment at all.
    assert!(
        printed.contains("pane=[1]"),
        "pane environment was not populated at all: {printed}"
    );
}

/// A signal reaches the job holding the terminal, which typed input cannot promise.
#[test]
fn signal_reaches_the_foreground_job_and_reports_the_exit() {
    let fixture = Fixture::start("signal");
    // `--hold` keeps the pane open after the process dies, so its exit is still readable.
    let opened = fixture.json(&["run", "sleep 300", "--hold"]);
    let pane = opened["pane_id"].as_u64().unwrap().to_string();
    // Wait for the child to exist before signalling it; `run` returns as soon as the PTY is up.
    for _ in 0..50 {
        let inspected = fixture.json(&["inspect", "--pane-id", &pane]);
        if inspected["pane"]["process"]["pid"].as_u64().unwrap_or(0) != 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let signalled = fixture.json(&["signal", "INT", "--pane-id", &pane]);
    assert_eq!(signalled["signal"], "INT");
    assert!(signalled["process_group"].as_u64().unwrap_or(0) > 0);

    for _ in 0..100 {
        let inspected = fixture.json(&["inspect", "--pane-id", &pane]);
        if inspected["pane"]["process_state"] == "exited" {
            // The exit carries the signal, not an exit code: a caller can tell "I killed it" from
            // "it finished".
            assert_eq!(
                inspected["pane"]["process"]["exit"]["signal"], 2,
                "{inspected}"
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the pane never exited after SIGINT");
}

/// The gap `get-text` cannot close: output the grid has already overwritten.
#[test]
fn transcript_and_wait_output_see_what_the_screen_lost() {
    let fixture = Fixture::start("transcript");
    let before = fixture.json(&["inspect", "--pane-id", "1"])["pane"]["output_offset"]
        .as_u64()
        .unwrap();

    // A carriage return, not a newline: the marker never survives on screen, because `DONE` is
    // written over it in the same line. The marker is assembled at runtime so it does not appear
    // in the echoed command either — otherwise the screen would still contain it and the
    // comparison below would prove nothing.
    assert!(
        fixture
            .msg(&[
                "submit",
                "--pane-id",
                "1",
                r#"A=fla; B=sh; printf '%s%s\rDONE\n' "$A" "$B""#,
            ])
            .status
            .success()
    );

    let matched = fixture.json(&[
        "wait",
        "output",
        "flash",
        "--pane-id",
        "1",
        "--after-offset",
        &before.to_string(),
        "--timeout",
        "5s",
    ]);
    assert!(matched["output_offset"].as_u64().unwrap() > before);

    let transcript = fixture.json(&[
        "transcript",
        "--pane-id",
        "1",
        "--after-offset",
        &before.to_string(),
    ]);
    let text = transcript["text"].as_str().unwrap();
    assert!(
        text.contains("flash"),
        "transcript lost the output: {text:?}"
    );
    assert!(text.contains("DONE"));
    assert!(transcript["dropped_before_offset"].is_null());

    // The screen, meanwhile, has only what survived the overwrite. This is the whole reason the
    // transcript exists, so the test says so rather than assuming it.
    let output = fixture.msg(&["get-text", "--pane-id", "1", "--source", "recent"]);
    let visible = String::from_utf8_lossy(&output.stdout);
    assert!(
        !visible.contains("flash"),
        "the screen still had the overwritten text, so this proves nothing: {visible:?}"
    );

    // An offset that has scrolled out of the window is reported, never silently shortened.
    let gapped = fixture.json(&["transcript", "--pane-id", "1", "--after-offset", "0"]);
    assert!(gapped["retained_from_offset"].is_number());
}

/// Explicit targeting is what lets automation drive a pane nobody is looking at.
#[test]
fn mouse_encodes_pane_local_cells_for_a_pane_that_is_not_visible() {
    let fixture = Fixture::start("mouse");
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );
    // Put the target on a tab that is not selected, so a hit-tested implementation would miss it.
    let scratch = fixture.json(&["new-tab", "--name", "scratch"]);
    assert!(
        fixture
            .msg(&["select-tab", "--tab-name", "scratch"])
            .status
            .success()
    );
    assert!(scratch["tab_id"].is_number());

    // A reader that enables SGR mouse reporting and echoes what it receives.
    assert!(
        fixture
            .msg(&[
                "submit",
                "--pane-id",
                "2",
                r"printf '\033[?1000h\033[?1006h'; cat -v",
            ])
            .status
            .success()
    );
    let mut before = None;
    for _ in 0..100 {
        let inspected = fixture.json(&["inspect", "--pane-id", "2"]);
        if inspected["pane"]["modes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|mode| mode == "mouse_clicks")
        {
            before = inspected["pane"]["output_offset"].as_u64();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let before = before.expect("the pane never enabled mouse reporting");

    let clicked = fixture.json(&[
        "mouse",
        "click",
        "--cell-column",
        "5",
        "--cell-row",
        "2",
        "--pane-id",
        "2",
    ]);
    assert_eq!(clicked["events"], 2, "a click is a press and a release");
    assert_eq!(clicked["cell"]["column"], 5);
    assert_eq!(clicked["cell"]["row"], 2);

    assert!(
        fixture
            .msg(&[
                "wait",
                "output",
                r"\[<0;6;3M",
                "--regex",
                "--pane-id",
                "2",
                "--after-offset",
                &before.to_string(),
                "--timeout",
                "5s",
            ])
            .status
            .success(),
        "the pane never received a press at its own cell 5,2 (SGR is one-based)"
    );
    // The release too, so a gesture cannot leave a button held.
    assert!(
        fixture
            .msg(&[
                "wait",
                "output",
                r"\[<0;6;3m",
                "--regex",
                "--pane-id",
                "2",
                "--after-offset",
                &before.to_string(),
                "--timeout",
                "5s",
            ])
            .status
            .success()
    );

    // A position outside the pane is refused rather than clamped onto some other pane.
    let outside = fixture.msg(&[
        "mouse",
        "click",
        "--cell-column",
        "9999",
        "--cell-row",
        "0",
        "--pane-id",
        "2",
    ]);
    assert!(!outside.status.success());
    assert!(
        String::from_utf8_lossy(&outside.stderr).contains("outside the pane"),
        "{}",
        String::from_utf8_lossy(&outside.stderr)
    );
}

/// A setter can be replayed; a toggle cannot.
#[test]
fn set_flag_is_idempotent_and_reports_whether_anything_changed() {
    let fixture = Fixture::start("set-flag");
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );

    let first = fixture.json(&["set-flag", "zoom", "--on", "--pane-id", "1"]);
    assert_eq!(first["enabled"], true);
    assert_eq!(first["changed"], true);

    // The property a toggle cannot have: running it again leaves the state alone.
    let again = fixture.json(&["set-flag", "zoom", "--on", "--pane-id", "1"]);
    assert_eq!(again["enabled"], true);
    assert_eq!(again["changed"], false, "a setter must be idempotent");

    let off = fixture.json(&["set-flag", "zoom", "--off", "--pane-id", "1"]);
    assert_eq!(off["enabled"], false);
    assert_eq!(off["changed"], true);

    // Turning zoom off on a pane that was not the zoomed one is a no-op, not a way to unzoom
    // somebody else.
    assert!(
        fixture
            .msg(&["set-flag", "zoom", "--on", "--pane-id", "1"])
            .status
            .success()
    );
    let other = fixture.json(&["set-flag", "zoom", "--off", "--pane-id", "2"]);
    assert_eq!(other["changed"], false, "{other}");
    assert_eq!(
        fixture.json(&["layout"])["tabs"][0]["zoomed_pane_id"],
        1,
        "unzooming pane 2 cleared pane 1's zoom"
    );

    // Pinning refuses a tiled pane rather than silently doing nothing.
    let pinned = fixture.msg(&["set-flag", "pinned", "--on", "--pane-id", "2"]);
    assert!(!pinned.status.success());
    assert!(
        String::from_utf8_lossy(&pinned.stderr).contains("only floating panes"),
        "{}",
        String::from_utf8_lossy(&pinned.stderr)
    );
}

#[test]
fn resize_pane_sets_an_exact_size_and_move_pane_relocates_without_respawning() {
    let fixture = Fixture::start("resize-move");
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );

    let resized = fixture.json(&["resize-pane", "--pane-id", "1", "--columns", "20"]);
    assert_eq!(
        resized["columns"], 20,
        "resize-pane must land on the exact size, not near it: {resized}"
    );
    // The neighbour absorbed the difference rather than the tab growing.
    let layout = fixture.json(&["layout"]);
    let total: u64 = layout["tabs"][0]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["geometry"]["width"].as_u64().unwrap())
        .sum();
    assert_eq!(total, layout["area"]["width"].as_u64().unwrap());

    // A pane with no split on the requested axis cannot be given a size on it.
    let vertical = fixture.msg(&["resize-pane", "--pane-id", "1", "--rows", "5"]);
    assert!(!vertical.status.success());

    // Name the pane first: the move must carry its identity, not just its process.
    assert!(
        fixture
            .msg(&["pane-rename", "--pane-id", "1", "--name", "mover"])
            .status
            .success()
    );
    let scratch = fixture.json(&["new-tab", "--name", "scratch"]);
    let scratch_id = scratch["tab_id"].as_u64().unwrap().to_string();

    let moved = fixture.json(&["move-pane", "--pane-id", "1", "--to-tab", &scratch_id]);
    assert_eq!(moved["moved"], "tab");
    assert_eq!(moved["tab_id"].as_u64().unwrap().to_string(), scratch_id);

    // Same pane, same name, new tab. A move that respawned anything would lose both.
    let inspected = fixture.json(&["inspect", "--pane-name", "mover"]);
    assert_eq!(inspected["pane"]["pane_id"], 1);
    assert_eq!(
        inspected["pane"]["tab_id"].as_u64().unwrap().to_string(),
        scratch_id
    );

    // A swap trades tree positions and leaves both panes alive.
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );
    let before = fixture.json(&["inspect", "--pane-id", "1"])["pane"]["split_path"].clone();
    let swapped = fixture.json(&["move-pane", "--pane-id", "1", "--swap", "right"]);
    assert_eq!(swapped["moved"], "swap");
    assert_ne!(
        fixture.json(&["inspect", "--pane-id", "1"])["pane"]["split_path"],
        before,
        "the swap did not move the pane"
    );
}

/// A plan is one connection, and results flow between its steps.
#[test]
fn run_plan_binds_results_between_steps_and_verifies_them() {
    let fixture = Fixture::start("plan");
    let plan = fixture.directory.path().join("plan.json");
    fs::write(
        &plan,
        r#"{
  "version": 1,
  "steps": [
    {"id": "split", "method": "split", "params": {"axis": "Horizontal"}, "pane_id": 1,
     "bind": {"right": "/new_pane_id"}},
    {"id": "name", "method": "pane_rename", "pane_id": {"$ref": "right"},
     "params": {"name": "worker"},
     "assert": {"result_pointer": "/pane_name", "result_equals": "worker"}},
    {"id": "run", "method": "submit_line", "pane_name": "worker",
     "params": {"text": "printf 'plan-ran\\n'", "report": true},
     "verify": {"screen_changed": true, "capture": true, "timeout_ms": 5000},
     "assert": {"text_contains": "plan-ran", "timeout_ms": 5000}},
    {"id": "confirm", "method": "wait_text", "pane_name": "worker",
     "params": {"text": "plan-ran", "regex": false, "after_screen": null, "timeout_ms": 5000}}
  ]
}"#,
    )
    .unwrap();

    let output = fixture.msg(&["run-plan", "--file", plan.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = ndjson(&output.stdout);
    assert_eq!(events[0]["type"], "plan_started");
    assert_eq!(events[0]["mode"], "execute");
    assert_eq!(events.last().unwrap()["status"], "ok");
    assert_eq!(events.last().unwrap()["failures"], 0);

    let step = |id: &str| {
        events
            .iter()
            .find(|event| event["id"] == id)
            .unwrap_or_else(|| panic!("no step {id} in {events:?}"))
            .clone()
    };
    for id in ["split", "name", "run", "confirm"] {
        assert_eq!(step(id)["status"], "ok", "{id} did not run");
    }
    // The second step targeted a pane the first one created; without binding it could not have.
    assert_eq!(step("name")["result"]["pane_name"], "worker");
    // Verification rides inside the step, so its result is part of that step's answer.
    let verification = &step("run")["result"]["verification"];
    assert!(verification["screen"].is_object(), "{verification}");
    assert!(verification["capture"].is_string(), "{verification}");
}

#[test]
fn run_plan_preflight_skips_mutations_and_validation_rejects_a_plan_whole() {
    let fixture = Fixture::start("plan-guards");
    let plan = fixture.directory.path().join("plan.json");
    fs::write(
        &plan,
        r#"{
  "version": 1,
  "steps": [
    {"id": "look", "method": "list_panes"},
    {"id": "change", "method": "split", "params": {"axis": "Horizontal"}, "pane_id": 1}
  ]
}"#,
    )
    .unwrap();

    let preflight = fixture.msg(&["run-plan", "--file", plan.to_str().unwrap(), "--preflight"]);
    assert!(preflight.status.success());
    let events = ndjson(&preflight.stdout);
    let step = |id: &str| {
        events
            .iter()
            .find(|event| event["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(step("look")["status"], "ok");
    assert_eq!(step("change")["status"], "skipped");
    assert_eq!(step("change")["reason"], "preflight_mutation");
    // The mutation really was skipped, not merely reported as skipped.
    assert_eq!(
        fixture.json(&["list-panes"])["panes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let dry = fixture.msg(&["run-plan", "--file", plan.to_str().unwrap(), "--dry-run"]);
    assert!(dry.status.success());
    for event in ndjson(&dry.stdout).iter().filter(|e| e["type"] == "step") {
        assert_eq!(event["status"], "planned");
    }

    // A plan is rejected before any of it runs, so a typo on the last step does not first perform
    // the mutations in the steps before it.
    let forward = fixture.directory.path().join("forward.json");
    fs::write(
        &forward,
        r#"{"version":1,"steps":[
          {"id":"uses","method":"inspect","pane_id":{"$ref":"later"}},
          {"id":"binds","method":"list_panes","bind":{"later":"/panes/0/pane_id"}}]}"#,
    )
    .unwrap();
    let rejected = fixture.msg(&["run-plan", "--file", forward.to_str().unwrap()]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("no earlier step binds"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(
        rejected.stdout.is_empty(),
        "a rejected plan must not have started running: {:?}",
        String::from_utf8_lossy(&rejected.stdout)
    );

    let unknown = fixture.directory.path().join("unknown.json");
    fs::write(
        &unknown,
        r#"{"version":1,"steps":[{"id":"nope","method":"teleport"}]}"#,
    )
    .unwrap();
    let refused = fixture.msg(&["run-plan", "--file", unknown.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("does not serve"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// The race every inspect-then-act pair has, and the retry every lost reply causes.
#[test]
fn expectations_reject_stale_actions_and_idempotency_keys_apply_once() {
    let fixture = Fixture::start("atomicity");
    let sequence = fixture.json(&["inspect", "--pane-id", "1"])["pane"]["screen_sequence"]
        .as_u64()
        .unwrap();

    // A current expectation is accepted.
    assert!(
        fixture
            .msg(&[
                "--expect-screen",
                &sequence.to_string(),
                "typing",
                "--pane-id",
                "1",
                "x",
            ])
            .status
            .success()
    );

    // A stale one is refused before anything reaches the PTY.
    let stale = fixture.msg(&[
        "--expect-screen",
        "999999",
        "typing",
        "--pane-id",
        "1",
        "never-typed",
    ]);
    assert!(!stale.status.success());
    let message = String::from_utf8_lossy(&stale.stderr);
    assert!(message.contains("invalid_state"), "{message}");
    assert!(
        !String::from_utf8_lossy(&fixture.msg(&["transcript", "--pane-id", "1"]).stdout)
            .contains("never-typed"),
        "a refused request still reached the PTY"
    );

    // A retried mutation is applied once, and the retry gets the first answer back.
    let first = fixture.json(&[
        "--idempotency-key",
        "k1",
        "split",
        "horizontal",
        "--pane-id",
        "1",
    ]);
    let retry = fixture.json(&[
        "--idempotency-key",
        "k1",
        "split",
        "horizontal",
        "--pane-id",
        "1",
    ]);
    assert_eq!(first, retry, "a retry must replay the original reply");
    assert_eq!(
        fixture.json(&["list-panes"])["panes"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "the retry created a second pane"
    );

    // An observation refuses a key: replaying a cached read would be a lie about the present.
    let observation = fixture.msg(&["--idempotency-key", "k2", "get-text", "--pane-id", "1"]);
    assert!(!observation.status.success());

    // A failed request releases its key, so a corrected retry can use it.
    let failed = fixture.msg(&[
        "--idempotency-key",
        "k3",
        "pane-rename",
        "--pane-id",
        "9999",
        "--name",
        "ghost",
    ]);
    assert!(!failed.status.success());
    assert!(
        fixture
            .msg(&[
                "--idempotency-key",
                "k3",
                "pane-rename",
                "--pane-id",
                "1",
                "--name",
                "real"
            ])
            .status
            .success(),
        "a key claimed by a failed request stayed claimed"
    );
}

/// A command boundary is reported by the shell or not known at all.
#[test]
fn shell_command_returns_a_real_exit_status_and_refuses_a_shell_that_reports_none() {
    let fixture = Fixture::start("shell-command");

    // The fixture shell emits no OSC 133, so the boundary is genuinely unknowable. Refused rather
    // than guessed at from prompt text, which is the whole point of requiring the markers.
    let refused = fixture.msg(&["shell-command", "true", "--pane-id", "1"]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("OSC 133"), "{message}");

    // A pane whose shell does report boundaries. bash needs no rc file for this: a DEBUG trap
    // marks the start of a command and PROMPT_COMMAND marks its end with the real status.
    let opened = fixture.json(&["run", "exec bash --norc --noprofile", "--hold"]);
    let pane = opened["pane_id"].as_u64().unwrap().to_string();
    for setup in [
        r#"trap 'printf "\033]133;C\007"' DEBUG"#,
        r#"PROMPT_COMMAND='printf "\033]133;D;%s\007" "$?"'"#,
    ] {
        assert!(
            fixture
                .msg(&["submit", "--pane-id", &pane, setup])
                .status
                .success()
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    // Wait for the markers to be seen before relying on them.
    for _ in 0..50 {
        if fixture
            .msg(&[
                "shell-command",
                "true",
                "--pane-id",
                &pane,
                "--timeout",
                "5s",
            ])
            .status
            .success()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    for (command, expected) in [("true", 0), ("false", 1), ("(exit 7)", 7)] {
        let result = fixture.json(&[
            "shell-command",
            command,
            "--pane-id",
            &pane,
            "--timeout",
            "10s",
        ]);
        assert_eq!(
            result["exit_code"], expected,
            "`{command}` reported the wrong status: {result}"
        );
        // The status comes from the shell, so it is the command's own, not a guess from output.
        assert!(result["command_id"].as_u64().unwrap() > 0);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert!(result["cwd"].is_string(), "{result}");
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        assert!(result["cwd"].is_null(), "{result}");
    }

    // One line, one command: a newline would submit two and the marker waited for would belong to
    // whichever finished first.
    let multiline = fixture.msg(&["shell-command", "true\nfalse", "--pane-id", &pane]);
    assert!(!multiline.status.success());
}

#[test]
fn capture_reveals_waits_and_reads_in_one_request() {
    let fixture = Fixture::start("capture");
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["new-tab", "--name", "elsewhere"])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["select-tab", "--tab-name", "elsewhere"])
            .status
            .success()
    );

    // The target is on a tab nobody is looking at. `capture` activates it as part of the read,
    // which is the sequencing a caller would otherwise have to get right itself.
    let captured = fixture.json(&["capture", "--pane-id", "2", "--stable", "200ms", "--grid"]);
    assert_eq!(captured["pane_id"], 2);
    assert!(captured["text"].is_string());
    assert!(captured["grid"].is_object(), "--grid was ignored");
    assert!(captured["geometry"].is_object());
    assert!(captured["screen_sequence"].is_number());
    assert_eq!(
        fixture.json(&["layout"])["active_tab_id"],
        fixture.json(&["inspect", "--pane-id", "2"])["pane"]["tab_id"],
        "capture did not reveal the pane's tab"
    );

    // `--no-activate` reads where the pane is, for a caller that must not disturb the layout.
    assert!(
        fixture
            .msg(&["select-tab", "--tab-name", "elsewhere"])
            .status
            .success()
    );
    let elsewhere = fixture.json(&["list-tabs"])["active_tab_id"].clone();
    let quiet = fixture.json(&["capture", "--pane-id", "2", "--no-activate"]);
    assert_eq!(quiet["pane_id"], 2);
    assert_eq!(
        fixture.json(&["list-tabs"])["active_tab_id"],
        elsewhere,
        "--no-activate changed the selected tab"
    );
}

/// A row-scoped assertion parks on its own pane while another client can make progress.
#[test]
fn run_plan_waits_for_the_right_rows_and_keeps_other_panes_live() {
    let fixture = Fixture::start("plan-rows");
    let other = fixture.json(&["split", "horizontal", "--pane-id", "1"])["new_pane_id"]
        .as_u64()
        .unwrap()
        .to_string();
    let dir = fixture.directory.path();
    let plan = dir.join("plan.json");
    let report = dir.join("plan.sarif");
    let original = fixture.json(&["inspect", "--pane-id", "1"])["pane"]["output_offset"]
        .as_u64()
        .unwrap();
    let script = r"printf '\033[1;1HROW-%s' MARK";
    fs::write(&plan, serde_json::to_vec(&serde_json::json!({"version":1,"steps":[
        {"id":"target","method":"inspect","pane_id":1,"bind":{"pane":"/pane/pane_id"}},
        {"id":"row","method":"submit_line","params":{"text":script,"report":true},"pane_id":1,
         "assert":{"pane_id":{"$ref":"pane"},"text_contains":"ROW-MARK","lines_from_bottom":3,"timeout_ms":5000}},
        {"id":"fail","method":"inspect","pane_id":1,"on_error":"continue",
         "assert":{"result_pointer":"/pane/pane_id","result_equals":false}},
        {"id":"pass","method":"inspect","pane_id":1,
         "assert":{"result_pointer":"/pane/pane_id","result_equals":1}}
    ]})).unwrap()).unwrap();
    let mut runner = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "run-plan",
            "--file",
            plan.to_str().unwrap(),
            "--report",
            "sarif",
            "--output",
            report.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The action put its string in the first row. Waiting on raw PTY bytes proves it ran.
    assert!(
        fixture
            .msg(&[
                "wait",
                "output",
                "ROW-MARK",
                "--after-offset",
                &original.to_string(),
                "--pane-id",
                "1",
                "--timeout",
                "5s"
            ])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["submit", "--pane-id", &other, "printf 'OTHER-%s' ACTIVE"])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&[
                "wait",
                "text",
                "OTHER-ACTIVE",
                "--pane-id",
                &other,
                "--timeout",
                "3s"
            ])
            .status
            .success()
    );
    assert!(
        runner.try_wait().unwrap().is_none(),
        "text outside the requested rows matched"
    );
    assert!(
        fixture
            .msg(&[
                "submit",
                "--pane-id",
                "1",
                r"printf '\033[999;1HROW-%s' MARK"
            ])
            .status
            .success()
    );
    let output = runner.wait_with_output().unwrap();
    let events = ndjson(&output.stdout);
    assert_eq!(events[2]["status"], "ok", "{events:?}");
    assert_eq!(events[3]["status"], "error");
    assert_eq!(events[4]["status"], "ok");
    assert_eq!(events[5]["status"], "completed_with_errors");
    assert!(!output.status.success());
    let artifact: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(artifact["version"], "2.1.0");
    assert_eq!(artifact["runs"][0]["results"][2]["level"], "error");
    assert_eq!(artifact["runs"][0]["results"][3]["kind"], "pass");
}

#[test]
fn run_plan_reports_timeout_and_rejects_invalid_assertions_before_mutating() {
    let fixture = Fixture::start("plan-report");
    let plan = fixture.directory.path().join("plan.json");
    let report = fixture.directory.path().join("plan.xml");
    let args = [
        "run-plan",
        "--file",
        plan.to_str().unwrap(),
        "--report",
        "junit",
        "--output",
        report.to_str().unwrap(),
    ];
    fs::write(&plan, r#"{"version":1,"steps":[
        {"id":"first","method":"split","pane_id":1,"params":{"axis":"Horizontal"}},
        {"id":"bad","method":"inspect","pane_id":1,"assert":{"text_contains":"x","lines_from_bottom":1001}}]}"#).unwrap();
    let invalid = fixture.msg(&args);
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(!report.exists());
    assert_eq!(
        fixture.json(&["list-panes"])["panes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    fs::write(&plan, r#"{"version":1,"steps":[
        {"id":"empty","method":"session_inspect","assert":{"result_pointer":"/outer","result_equals":null}},
        {"id":"timeout","method":"inspect","pane_id":1,"assert":{"text_contains":"ABSENT","timeout_ms":60}},
        {"id":"after","method":"split","pane_id":1,"params":{"axis":"Horizontal"}}]}"#).unwrap();
    let failed = fixture.msg(&args);
    let events = ndjson(&failed.stdout);
    assert!(!failed.status.success());
    assert_eq!(events[1]["status"], "ok", "{events:?}");
    assert!(
        events[2]["error"].as_str().unwrap().contains("timeout"),
        "{events:?}"
    );
    assert_eq!(events[3]["status"], "failed");
    assert_eq!(
        fixture.json(&["list-panes"])["panes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let xml = fs::read_to_string(&report).unwrap();
    assert!(xml.contains(r#"tests="2" failures="1""#), "{xml}");
    assert!(xml.contains(r#"name="timeout"><failure"#));
}

/// Every NDJSON line a plan run emitted.
fn ndjson(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(bytes)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect()
}

/// Several agents share one session; a lease is how one says a pane is theirs.
#[test]
fn a_lease_excludes_other_automation_without_locking_anyone_out() {
    let fixture = Fixture::start("lease");
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );

    // Nothing held: everything is allowed. Leases are advisory, so adding the mechanism must not
    // make anything that worked before start failing.
    assert!(
        fixture
            .msg(&["typing", "--pane-id", "1", "x"])
            .status
            .success()
    );

    let held = fixture.json(&[
        "lease",
        "acquire",
        "--scope",
        "input",
        "--pane-id",
        "1",
        "--holder",
        "agent-a",
    ]);
    let lease = held["lease_id"].as_str().unwrap().to_owned();
    assert_eq!(held["scope"], "input");

    // Another caller is refused, and told who has it rather than just that it failed.
    let refused = fixture.msg(&["typing", "--pane-id", "1", "x"]);
    assert!(!refused.status.success());
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(message.contains("lease_denied"), "{message}");
    assert!(message.contains("agent-a"), "{message}");

    // The holder acts under it.
    assert!(
        fixture
            .msg(&["--lease", &lease, "typing", "--pane-id", "1", "x"])
            .status
            .success()
    );
    // Observation is never excluded: watching a pane changes nothing about it.
    assert!(
        fixture
            .msg(&["get-text", "--pane-id", "1"])
            .status
            .success()
    );
    // An unleased pane is unaffected, and so is a scope nobody holds on this one.
    assert!(
        fixture
            .msg(&["typing", "--pane-id", "2", "x"])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["set-flag", "zoom", "--on", "--pane-id", "1"])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["set-flag", "zoom", "--off", "--pane-id", "1"])
            .status
            .success()
    );

    // A second holder of the same scope is refused at acquire time, not at use time.
    let contested = fixture.msg(&[
        "lease",
        "acquire",
        "--scope",
        "input",
        "--pane-id",
        "1",
        "--holder",
        "agent-b",
    ]);
    assert!(!contested.status.success());

    assert_eq!(
        fixture.json(&["lease", "list"])["leases"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(fixture.msg(&["lease", "release", &lease]).status.success());
    assert!(
        fixture
            .msg(&["typing", "--pane-id", "1", "x"])
            .status
            .success(),
        "releasing the lease did not free the pane"
    );

    // A lease must expire, so a crashed holder cannot keep a pane forever.
    let unbounded = fixture.msg(&[
        "lease",
        "acquire",
        "--scope",
        "input",
        "--pane-id",
        "1",
        "--ttl",
        "48h",
    ]);
    assert!(!unbounded.status.success());
}

/// A recording reproduces a session's shape without becoming a credential dump.
#[test]
fn a_recording_replays_output_and_never_stores_what_was_typed() {
    let fixture = Fixture::start("record");
    let path = fixture.directory.path().join("recording.ndjson");

    assert_eq!(fixture.json(&["record", "status"])["recording"], false);
    let started = fixture.json(&["record", "start", path.to_str().unwrap()]);
    assert_eq!(started["recording"], true);
    // Nothing is written until it stops, so a running recording cannot be half-read.
    assert!(!path.exists());

    // A marker that is typed, so it must NOT survive into the file as text, and output derived
    // from it, which must.
    assert!(
        fixture
            .msg(&[
                "submit",
                "--pane-id",
                "1",
                r#"S=hunter2-typed-secret; printf 'echoed-%s\n' "${S#hunter2-}""#,
            ])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&[
                "wait",
                "output",
                "echoed-typed-secret",
                "--pane-id",
                "1",
                "--timeout",
                "5s"
            ])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["split", "horizontal", "--pane-id", "1"])
            .status
            .success()
    );

    let stopped = fixture.json(&["record", "stop"]);
    assert!(stopped["events"].as_u64().unwrap() > 0);
    assert_eq!(stopped["dropped_events"], 0);
    assert_eq!(fixture.json(&["record", "status"])["recording"], false);

    let raw = fs::read_to_string(&path).unwrap();
    // The input frame records that a pane was written to and how much, never the bytes.
    assert!(
        raw.contains("\"submit_line\""),
        "no input class was recorded"
    );
    assert!(
        !raw.contains("hunter2"),
        "the recording stored what was typed"
    );

    let output = fixture.msg(&["replay", "--pane-id", "1"]);
    // `replay` is a top-level command, not a `msg` one: it reads a file and talks to no session.
    let _ = output;
    let replayed: Value = serde_json::from_slice(
        &Command::new(fixture.binary)
            .args(["replay"])
            .arg(&path)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert!(replayed["events"].as_u64().unwrap() > 0);
    assert!(
        replayed["gap"].is_null(),
        "an unbounded recording reported a gap"
    );
    let pane = replayed["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == 1)
        .expect("no pane 1 in the replay");
    assert!(
        pane["text"]
            .as_str()
            .unwrap()
            .contains("echoed-typed-secret"),
        "replay did not reconstruct the pane's output: {pane}"
    );
}

/// A pane cannot inherit the outer identity, so the session publishes the live one instead.
#[test]
fn the_session_reports_the_presenting_window_or_says_there_is_none() {
    let fixture = Fixture::start("outer");
    // Detached: there is no window presenting this session, and saying so is the useful answer.
    // A stale value here is exactly the bug the environment scrub removed.
    let inspected = fixture.json(&["session-inspect"]);
    assert!(
        inspected["outer"].is_null(),
        "a detached session claimed a presenting window: {}",
        inspected["outer"]
    );
    assert_eq!(
        inspected["clients"].as_array().map(Vec::len),
        Some(0),
        "the fixture session is not attached"
    );
    assert!(inspected["presenter_client_id"].is_null());

    // The per-pane crop is absent for the same reason: a rectangle in a window that is not there
    // would be confidently wrong.
    let pane = fixture.json(&["inspect", "--pane-id", "1"]);
    assert!(pane["pane"]["outer_crop"].is_null(), "{pane}");

    // Whatever the session reports, it never carries anything that could reach the outer
    // presenter. This is the standing invariant the whole struct exists to keep.
    let encoded = serde_json::to_string(&inspected).unwrap();
    for secret in [
        "VIVID_ROOT_SECRET",
        "VIVID_ENDPOINT",
        "root_secret",
        "token",
    ] {
        assert!(
            !encoded.contains(secret),
            "session-inspect leaked {secret}: {encoded}"
        );
    }
}

#[test]
fn raw_output_waits_and_semantic_events_agree_with_the_retained_stream() {
    use base64::Engine as _;
    use std::io::BufRead as _;
    use std::time::Duration;

    let fixture = Fixture::start("stream-bytes");
    let before = fixture.json(&["transcript", "--pane-id", "1"])["output_offset"]
        .as_u64()
        .unwrap();
    let command = r"printf '\377\376\033]2;stream-title\007\033]7;file:///work/one\007\007'";
    assert!(
        fixture
            .msg(&["submit", command, "--pane-id", "1"])
            .status
            .success()
    );
    fixture.json(&[
        "wait",
        "output",
        "//4=",
        "--base64",
        "--after-offset",
        &before.to_string(),
        "--timeout",
        "3s",
        "--pane-id",
        "1",
    ]);
    let raw = fixture.msg(&[
        "transcript",
        "--raw",
        "--after-offset",
        &before.to_string(),
        "--pane-id",
        "1",
    ]);
    assert!(raw.status.success());
    assert!(raw.stdout.windows(2).any(|part| part == [0xff, 0xfe]));
    assert!(
        !fixture
            .msg(&["wait", "output", "**", "--base64", "--pane-id", "1"])
            .status
            .success()
    );
    assert!(fixture.json(&["get-selection", "--pane-id", "1"])["text"].is_null());

    let mut child = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "subscribe",
            "--after",
            "0",
            "--pane-id",
            "1",
            "--name",
            "pane.output",
            "--name",
            "pane.title_changed",
            "--name",
            "pane.directory_changed",
            "--name",
            "pane.bell",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut last = None;
        let (mut title, mut directory) = (false, false);
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            let item: Value = serde_json::from_str(&line).unwrap();
            let p = &item["payload"];
            match item["name"].as_str() {
                Some("pane.output") => {
                    let chunk = base64::engine::general_purpose::STANDARD
                        .decode(p["base64"].as_str().unwrap())
                        .unwrap();
                    let from = p["from_offset"].as_u64().unwrap();
                    assert!(last.is_none_or(|previous| previous == from));
                    last = Some(p["output_offset"].as_u64().unwrap());
                    assert_eq!(last, Some(from + chunk.len() as u64));
                    if last.unwrap() > before {
                        bytes.extend_from_slice(&chunk[before.saturating_sub(from) as usize..]);
                    }
                }
                Some("pane.title_changed") => title = p["title"] == "stream-title",
                Some("pane.directory_changed") => directory = p["uri"] == "file:///work/one",
                Some("pane.bell") if p["count"] == 1 => {
                    let _ = tx.send((bytes, title, directory));
                    break;
                }
                _ => {}
            }
        }
    });
    let observed = rx.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    let _ = child.wait();
    let (bytes, title, directory) = observed.unwrap();
    assert!(title && directory);
    assert!(raw.stdout.starts_with(&bytes));
}

#[test]
fn a_paced_path_can_be_cancelled_without_blocking_other_requests() {
    use std::time::{Duration, Instant};
    let fixture = Fixture::start("paced-path");
    fixture.json(&["split", "horizontal", "--pane-id", "1"]);
    let reader = fixture.directory.path().join("reader.py");
    fs::write(
        &reader,
        r"import os,tty
tty.setraw(0)
os.write(1,b'MOUSE-READY\r\n')
buf=b''
while True:
    ch=os.read(0,1)
    if not ch: break
    buf+=ch
    if ch in (b'M', b'm'):
        os.write(1,buf.hex().encode()+b'\r\n')
        buf=b''
",
    )
    .unwrap();
    assert!(
        fixture
            .msg(&[
                "submit",
                &format!("exec python3 {}", reader.display()),
                "--pane-id",
                "1"
            ])
            .status
            .success()
    );
    fixture.json(&[
        "wait",
        "output",
        "MOUSE-READY",
        "--pane-id",
        "1",
        "--timeout",
        "3s",
    ]);
    let before = fixture.json(&["transcript", "--pane-id", "1"])["output_offset"]
        .as_u64()
        .unwrap();
    let mut child = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "mouse",
            "path",
            "--pane-id",
            "1",
            "--point",
            "1,1",
            "--point",
            "0.5,0.5rel",
            "--duration",
            "4s",
            "--timeout",
            "6s",
        ])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    // The raw-mode reader reports the bytes it actually received.
    fixture.json(&[
        "wait",
        "output",
        &hex::encode(b"\x1b[<0;2;2M"),
        "--after-offset",
        &before.to_string(),
        "--pane-id",
        "1",
        "--timeout",
        "2s",
    ]);
    assert_eq!(
        fixture.json(&["inspect", "--pane-id", "2"])["pane"]["pane_id"],
        2
    );
    let _ = child.kill();
    let _ = child.wait();
    fixture.json(&[
        "wait",
        "output",
        &hex::encode(b"\x1b[<0;2;2m"),
        "--after-offset",
        &before.to_string(),
        "--pane-id",
        "1",
        "--timeout",
        "2s",
    ]);
    let start = Instant::now();
    let completed = fixture.json(&[
        "mouse",
        "path",
        "--pane-id",
        "1",
        "--point",
        "0,0",
        "--point",
        "1,1",
        "--duration",
        "120ms",
        "--timeout",
        "2s",
    ]);
    assert!(start.elapsed() >= Duration::from_millis(120));
    assert_eq!(completed["events"], 2);
    for extra in [
        &["--point", "1,1px", "--point", "2,2px"][..],
        &["--point", "0,0", "--point", "1,1", "--wait-rendered"],
    ] {
        let mut args = vec!["mouse", "path", "--pane-id", "1"];
        args.extend_from_slice(extra);
        assert!(!fixture.msg(&args).status.success());
    }
    for (interrupt, error_code) in [
        ("reset-pane", "invalid_state"),
        ("close-pane", "pane_not_found"),
    ] {
        let offset = fixture.json(&["transcript", "--pane-id", "1"])["output_offset"]
            .as_u64()
            .unwrap()
            .to_string();
        let gesture = fixture
            .command()
            .args([
                "msg",
                "--target",
                &fixture.name,
                "mouse",
                "path",
                "--pane-id",
                "1",
                "--point",
                "2,2",
                "--point",
                "3,3",
                "--duration",
                "4s",
                "--timeout",
                "6s",
            ])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        fixture.json(&[
            "wait",
            "output",
            &hex::encode(b"\x1b[<0;3;3M"),
            "--after-offset",
            &offset,
            "--pane-id",
            "1",
            "--timeout",
            "2s",
        ]);
        assert!(fixture.msg(&[interrupt, "--pane-id", "1"]).status.success());
        let result = gesture.wait_with_output().unwrap();
        assert!(!result.status.success());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(error_code), "{stderr}");
        if interrupt == "reset-pane" {
            fixture.json(&[
                "wait",
                "output",
                &hex::encode(b"\x1b[<0;3;3m"),
                "--after-offset",
                &offset,
                "--pane-id",
                "1",
                "--timeout",
                "2s",
            ]);
        }
        assert_eq!(
            fixture.json(&["inspect", "--pane-id", "2"])["pane"]["pane_id"],
            2
        );
    }
}

#[test]
fn a_stalled_output_subscriber_leaves_peers_live_and_replay_reports_eviction() {
    use std::io::BufRead as _;
    use std::time::Duration;
    let fixture = Fixture::start("slow-output");
    fixture.json(&["split", "horizontal", "--pane-id", "1"]);
    let mut stalled = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "subscribe",
            "--after",
            "0",
            "--name",
            "pane.output",
            "--pane-id",
            "1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = stalled.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stdout);
        let mut first = String::new();
        let result = reader.read_line(&mut first);
        let _ = send.send((result, first, reader));
    });
    let (read, first, _unread_stdout) =
        recv.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|error| {
                let _ = stalled.kill();
                let _ = stalled.wait();
                panic!("stalled subscriber did not become ready: {error}");
            });
    assert!(read.unwrap() > 0);
    let seeded: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(seeded["name"], "pane.output");
    // Fill the existing two-MiB journal and the unread subscriber pipe while the other pane accepts commands.
    assert!(
        fixture
            .msg(&[
                "submit",
                r"head -c 2500000 /dev/zero; printf 'FLOOD-%s\n' END",
                "--pane-id",
                "1"
            ])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["submit", r"printf 'PEER-%s\n' READY", "--pane-id", "2"])
            .status
            .success()
    );
    fixture.json(&[
        "wait",
        "output",
        "PEER-READY",
        "--pane-id",
        "2",
        "--timeout",
        "5s",
    ]);
    fixture.json(&[
        "wait",
        "output",
        "FLOOD-END",
        "--pane-id",
        "1",
        "--timeout",
        "10s",
    ]);
    let _ = stalled.kill();
    let _ = stalled.wait();
    let mut replay = fixture
        .command()
        .args([
            "msg",
            "--target",
            &fixture.name,
            "subscribe",
            "--after",
            "0",
            "--name",
            "pane.bell",
            "--pane-id",
            "2",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = replay.stdout.take().unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut first = String::new();
        let _ = std::io::BufReader::new(stdout).read_line(&mut first);
        let _ = send.send(first);
    });
    let first = recv.recv_timeout(Duration::from_secs(5));
    let _ = replay.kill();
    let _ = replay.wait();
    let gap: Value = serde_json::from_str(&first.unwrap()).unwrap();
    assert_eq!(gap["type"], "gap");
    assert!(gap["to_sequence"].as_u64().unwrap() >= gap["from_sequence"].as_u64().unwrap());
}

/// A client that shows names must hear about every change to one, whoever made it.
#[test]
fn renames_and_view_changes_reach_subscribers() {
    let fixture = Fixture::start("rename-events");
    fixture.json(&["split", "horizontal", "--pane-id", "1"]);
    let tab_id = fixture.json(&["layout"])["tabs"][0]["tab_id"].clone();
    let events = Subscriber::start(&fixture, &["tab.renamed", "pane.renamed", "layout.changed"]);

    fixture.json(&[
        "rename-tab",
        "--tab-id",
        &tab_id.to_string(),
        "--name",
        "one",
    ]);
    let renamed = events.wait_for("tab.renamed");
    assert_eq!(renamed["tab_id"], tab_id);
    assert_eq!(renamed["tab_name"], "one");
    assert!(renamed["previous_tab_name"].is_null(), "{renamed}");
    fixture.json(&[
        "rename-tab",
        "--tab-id",
        &tab_id.to_string(),
        "--name",
        "two",
    ]);
    assert_eq!(events.wait_for("tab.renamed")["previous_tab_name"], "one");
    fixture.json(&["reset-tab-title", "--tab-id", &tab_id.to_string()]);
    let renamed = events.wait_for("tab.renamed");
    assert!(renamed["tab_name"].is_null(), "{renamed}");
    assert_eq!(renamed["previous_tab_name"], "two");

    fixture.json(&["pane-rename", "--pane-id", "1", "--name", "editor"]);
    let renamed = events.wait_for("pane.renamed");
    assert_eq!(renamed["pane_id"], 1);
    assert_eq!(renamed["pane_name"], "editor");
    assert!(renamed["previous_pane_name"].is_null(), "{renamed}");

    // Setting the name it already has is not a change. Were it reported, it would arrive before
    // the next pane's event.
    fixture.json(&["pane-rename", "--pane-id", "1", "--name", "editor"]);
    fixture.json(&["pane-rename", "--pane-id", "2", "--name", "tests"]);
    assert_eq!(events.wait_for("pane.renamed")["pane_id"], 2);

    // None of these splits or closes anything, but each changes what a client has to show.
    let revision = || {
        fixture.json(&["layout"])["layout_sequence"]
            .as_u64()
            .unwrap()
    };
    for change in [
        &["sync-input", "--on"][..],
        &["action", "toggle-sync-input"],
        &["action", "toggle-zoom"],
        &["action", "toggle-zoom"],
        &["action", "collapse-pane"],
        &["action", "restore-collapsed-pane"],
        &["focus", "--pane-id", "1"],
        &["action", "new-floating-pane"],
        &["action", "toggle-pane-pinned"],
    ] {
        let before = revision();
        assert!(fixture.msg(change).status.success(), "{change:?}");
        // An event still on its way from the change before this one does not count.
        while events.wait_for("layout.changed")["layout_revision"]
            .as_u64()
            .unwrap()
            <= before
        {}
        assert!(revision() > before, "{change:?} left the layout revision");
    }
}

/// Reordering tabs changes where they are and nothing else.
#[test]
fn a_tab_moves_and_the_active_one_stays_active() {
    let fixture = Fixture::start("move-tab");
    fixture.json(&["new-tab", "--name", "b"]);
    fixture.json(&["new-tab", "--name", "c"]);
    let order = || {
        let layout = fixture.json(&["layout"]);
        let tabs = layout["tabs"].as_array().unwrap();
        (
            tabs.iter()
                .map(|tab| tab["tab_id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            layout["active_tab_id"].as_u64().unwrap(),
        )
    };
    let (tabs, active) = order();
    let [first, second, third] = tabs[..] else {
        panic!("expected three tabs: {tabs:?}");
    };

    let moved = fixture.json(&["move-tab", "--tab-id", &third.to_string(), "--index", "0"]);
    assert_eq!(moved["tab_id"], third);
    assert_eq!(moved["display_index"], 0);
    assert_eq!(moved["previous_display_index"], 2);
    assert_eq!(order(), (vec![third, first, second], active));

    let moved = fixture.json(&["move-tab", "--tab-name", "b", "--index", "1"]);
    assert_eq!(moved["previous_display_index"], 2);
    assert_eq!(order(), (vec![third, second, first], active));

    // Without a selector it is the active tab that moves.
    fixture.json(&["move-tab", "--index", "2"]);
    let (tabs, now_active) = order();
    assert_eq!((tabs[2], now_active), (active, active));

    let refused = fixture.msg(&["move-tab", "--index", "3"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("invalid_params"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let stale = fixture.msg(&["move-tab", "--index", "0", "--expect-layout", "0"]);
    assert!(!stale.status.success(), "a stale layout guard was ignored");
    assert_eq!(order(), (tabs, now_active));
}

#[test]
fn removing_an_earlier_tab_preserves_the_active_tab() {
    for operation in ["close", "move"] {
        let fixture = Fixture::start(&format!("remove-{operation}"));
        let earlier = fixture.json(&["new-tab", "--name", "earlier"]);
        let later = fixture.json(&["new-tab", "--name", "later"]);
        fixture.json(&["move-tab", "--tab-name", "earlier", "--index", "0"]);
        let before = fixture.json(&["layout"]);
        assert_eq!(before["active_tab_id"], before["tabs"][1]["tab_id"]);
        if operation == "close" {
            fixture.json(&["close-tab", "--tab-name", "earlier"]);
        } else {
            fixture.json(&[
                "move-pane",
                "--pane-id",
                &earlier["pane_id"].to_string(),
                "--to-tab",
                &later["tab_id"].to_string(),
            ]);
        }
        let after = fixture.json(&["layout"]);
        assert_eq!(after["tabs"].as_array().unwrap().len(), 2);
        assert_eq!(
            after["active_tab_id"], before["active_tab_id"],
            "{operation}"
        );
    }
}

#[test]
fn a_rejected_move_preserves_both_tabs_and_zoom() {
    let fixture = Fixture::start("move-refusal");
    let destination = fixture.json(&["new-tab", "--name", "full"]);
    let mut anchor = destination["pane_id"].to_string();
    // Keep splitting the focused leaf until another horizontal split cannot fit.
    for _ in 0..8 {
        let split = fixture.msg(&["split", "horizontal", "--pane-id", &anchor]);
        if !split.status.success() {
            break;
        }
        anchor = serde_json::from_slice::<Value>(&split.stdout).unwrap()["new_pane_id"].to_string();
    }
    fixture.json(&["set-flag", "zoom", "--on", "--pane-id", "1"]);
    let before = fixture.json(&["layout"]);
    let refused = fixture.msg(&[
        "move-pane",
        "--pane-id",
        "1",
        "--to-tab",
        &destination["tab_id"].to_string(),
    ]);
    assert!(!refused.status.success());
    let after = fixture.json(&["layout"]);
    assert_eq!(before["layout_sequence"], after["layout_sequence"]);
    assert_eq!(before["tabs"], after["tabs"]);

    // A floating pane must also survive a rejected conversion to a tile.
    assert!(
        fixture
            .msg(&["focus", "--pane-id", &anchor])
            .status
            .success()
    );
    assert!(
        fixture
            .msg(&["action", "new-floating-pane"])
            .status
            .success()
    );
    let before = fixture.json(&["layout"]);
    let float = &before["tabs"][1]["focused_pane_id"];
    assert_ne!(float.to_string(), anchor);
    let refused = fixture.msg(&[
        "move-pane",
        "--pane-id",
        &float.to_string(),
        "--to-layer",
        "tiled",
    ]);
    assert!(!refused.status.success());
    let after = fixture.json(&["layout"]);
    assert_eq!(before["layout_sequence"], after["layout_sequence"]);
    assert_eq!(before["tabs"], after["tabs"]);
}

/// Subscribers must be able to tell a session that ended from a connection that broke.
#[test]
fn a_subscription_ends_with_its_session_and_says_so() {
    let fixture = Fixture::start("subscription-end");
    let mut events = Subscriber::start(&fixture, &["layout.changed"]);
    let killed = fixture
        .command()
        .args(["kill-session", "--target", &fixture.name])
        .output()
        .unwrap();
    assert!(killed.status.success());
    let end = loop {
        let record = events.next();
        if record["type"] != "event" {
            break record;
        }
    };
    assert_eq!(
        end,
        serde_json::json!({"type": "end", "reason": "session_ended"})
    );
    assert!(events.child.wait().unwrap().success());
}

/// `msg subscribe` reports session facts, so turning plugins off must not cut it.
#[test]
fn a_subscription_outlives_the_plugin_system() {
    let fixture = Fixture::start("subscription-plugins");
    let config = fixture.directory.path().join("vvmux.toml");
    let without_plugins = fs::read_to_string(&config).unwrap();
    let with_plugins = without_plugins.replace("enabled = false", "enabled = true");
    assert_ne!(with_plugins, without_plugins);
    fs::write(&config, with_plugins).unwrap();
    fixture.json(&["reload-config"]);
    assert_eq!(
        fixture.json(&["get-config"])["config"]["plugins"]["enabled"],
        true
    );

    let events = Subscriber::start(&fixture, &["pane.renamed"]);
    fs::write(&config, without_plugins).unwrap();
    fixture.json(&["reload-config"]);
    assert_eq!(
        fixture.json(&["get-config"])["config"]["plugins"]["enabled"],
        false
    );
    fixture.json(&["pane-rename", "--pane-id", "1", "--name", "after"]);
    assert_eq!(events.wait_for("pane.renamed")["pane_name"], "after");
}

/// A session from another vvmux version cannot be used, but hiding it looks like losing it.
#[test]
fn list_reports_foreign_and_stalled_sessions_alongside_healthy_ones() {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::time::{Duration, Instant};

    let fixture = Fixture::start("foreign");
    let registry = fs::read_dir(fixture.runtime.join("vvmux"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let mut foreign: Value = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    let mut asleep = foreign.clone();
    asleep["name"] = "asleep".into();
    let path = registry.with_file_name("session-asleep.json");
    fs::write(&path, serde_json::to_vec(&asleep).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut hash = String::new();
    for byte in &Sha256::digest(b"asleep")[..16] {
        write!(hash, "{byte:02x}").unwrap();
    }
    let socket = registry.with_file_name(format!("session-{hash}.sock"));
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    let version = foreign["vvmx_version"].as_u64().unwrap();
    foreign["name"] = "older".into();
    foreign["vvmx_version"] = (version - 1).into();
    let path = registry.with_file_name("session-older.json");
    fs::write(&path, serde_json::to_vec(&foreign).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    // Leave the connection queued without answering. Release it even if the probe hangs.
    let (stop, wait) = std::sync::mpsc::channel::<()>();
    let peer = std::thread::spawn(move || {
        let _ = wait.recv_timeout(Duration::from_secs(8));
        drop(listener);
    });
    let start = Instant::now();
    let listed = fixture.command().args(["list", "--json"]).output().unwrap();
    drop(stop);
    peer.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(6));
    assert!(listed.status.success());
    let listed: Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert_eq!(listed["client_vvmx_version"], version);
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 3, "{listed}");
    let session = |name: &str| {
        sessions
            .iter()
            .find(|session| session["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed: {listed}"))
    };
    assert_eq!(session(&fixture.name)["responsive"], true);
    assert_eq!(session("asleep")["responsive"], false);
    let older = session("older");
    assert_eq!(older["responsive"], false);
    assert_eq!(older["vvmx_version"], version - 1);
    assert!(older["error"].as_str().unwrap().contains("VVMX"), "{older}");

    // The plain listing stays a list of sessions that can be attached.
    let listed = fixture.command().arg("list").output().unwrap();
    assert!(listed.status.success());
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("older"));
    assert!(String::from_utf8_lossy(&listed.stderr).contains("cannot use session older"));
}
