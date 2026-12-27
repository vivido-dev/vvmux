#![cfg(windows)]

use std::fs;
use std::process::{Command, Output};

use serde_json::Value;

const BINARY: &str = env!("CARGO_BIN_EXE_vvmux");

struct SessionGuard {
    name: String,
    directory: tempfile::TempDir,
}

impl SessionGuard {
    fn start(prefix: &str) -> Self {
        let directory = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let name = directory
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        // Even an explicit --config still picks up %APPDATA%\vvmux\startup.toml.
        // A short-lived startup command can take the session pipe down between requests.
        let config = directory.path().join("vvmux");
        fs::create_dir(&config).unwrap();
        fs::write(
            config.join("config.toml"),
            "[general]\nshell = 'cmd.exe'\n[plugins]\nenabled = false\n[session]\nauto_snapshot = false\n",
        )
        .unwrap();
        run(Command::new(BINARY)
            .env("APPDATA", directory.path())
            .env("AGENT_MESH_WATCH", "off")
            .env("PROMPT", "VVMUX_READY$G")
            .args(["new", "--session", &name, "--detached"]));
        Self { name, directory }
    }

    fn command(&self, action: &str) -> Command {
        let mut command = Command::new(BINARY);
        command
            .env("APPDATA", self.directory.path())
            .args([action, "--target", &self.name]);
        command
    }

    #[track_caller]
    fn message(&self, arguments: &[&str]) -> Output {
        run(self.command("msg").args(arguments))
    }

    #[track_caller]
    fn wait_text(&self, text: &str) {
        self.message(&["wait", "text", text, "--pane-id", "1", "--timeout", "5s"]);
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = self.command("kill-session").output();
    }
}

#[test]
fn windows_session_exposes_structured_ai_automation() {
    let session = SessionGuard::start("automation-win-");
    // The daemon can answer requests before the pane is ready for input.
    session.wait_text("VVMUX_READY>");
    let inspect = json(session.message(&["session-inspect"]));
    assert_eq!(inspect["active_tab_id"], 1);
    assert_eq!(inspect["active_pane_id"], 1);

    let tabs = json(session.message(&["list-tabs"]));
    assert_eq!(tabs["tabs"][0]["tab_id"], 1);
    let selected = json(session.message(&["select-tab", "--tab-id", "1"]));
    assert_eq!(selected["tab_id"], 1);

    // Only cmd's expansion can match the result, even if ConPTY echoes the input.
    let report = json(session.message(&[
        "typing",
        "echo VVMUX-AUTOMATION-%VVMUX_PANE_ID%\r",
        "--pane-id",
        "1",
        "--report",
    ]));
    assert_eq!(report["pane_id"], 1);
    assert_eq!(report["pty_write_completed"], true);
    assert_eq!(report["application_consumption_observed"], false);
    session.wait_text("VVMUX-AUTOMATION-1");

    let diagnose = json(session.message(&["diagnose", "--all-panes", "--trace-limit", "16"]));
    assert_eq!(diagnose["schema_version"], 1);
    assert_eq!(diagnose["panes"][0]["pane"]["pane_id"], 1);

    let doctor = json(run(session.command("doctor").arg("--json")));
    assert_eq!(doctor["checks"]["registry_identity"], "ok");

    let bundle = session.directory.path().join("vvmux-debug.zip");
    run(session.command("debug-bundle").arg("--output").arg(&bundle));
    let archive = fs::read(bundle).unwrap();
    assert!(
        archive
            .windows(b"manifest.json".len())
            .any(|part| part == b"manifest.json")
    );
    assert!(
        !archive
            .windows(b"content/".len())
            .any(|part| part == b"content/")
    );
}

/// Concurrent clients race for the session pipe's single listening instance. A client that loses
/// that race sees `ERROR_PIPE_BUSY` and must wait for the next instance rather than fail.
#[test]
fn concurrent_clients_share_one_session_pipe() {
    let session = SessionGuard::start("pipe-busy-");
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..10 {
                    session.message(&["session-inspect"]);
                }
            });
        }
    });
}

#[track_caller]
fn run(command: &mut Command) -> Output {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "vvmux {:?} failed ({}): stdout={} stderr={}",
        command.get_args().collect::<Vec<_>>(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn json(output: Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON ({error}): {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}
