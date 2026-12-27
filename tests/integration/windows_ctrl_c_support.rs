#![cfg(windows)]

use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use vvmux_terminal::{
    Terminal,
    pty::{PtyControl, PtyInput, PtyProcess},
};

pub const PROMPT: &str = "VVMUX_CTRL_C_READY>";

pub struct AttachedSession {
    pub console: Console,
    directory: tempfile::TempDir,
}

impl AttachedSession {
    pub fn start(prefix: &str) -> Self {
        let directory = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let environment = crate::common::windows_session_environment(directory.path());
        let console = Console::spawn_with_env(directory.path(), environment.into());
        let mut session = Self { console, directory };
        let executable = env!("CARGO_BIN_EXE_vvmux");
        let command = format!("\"{executable}\" new -s {}\r", session.name());
        let console = &mut session.console;
        assert!(
            console.wait(Duration::from_secs(10), |terminal| {
                terminal.visible_text(0).contains(PROMPT)
            }),
            "no host shell prompt:\n{}",
            console.text()
        );
        console.input.send(command.as_bytes()).unwrap();
        assert!(
            console.wait(Duration::from_secs(15), |terminal| {
                terminal.alternate_screen() && terminal.visible_text(0).contains(PROMPT)
            }),
            "session did not reach its pane prompt:\n{}",
            console.text()
        );
        session
    }

    fn name(&self) -> &str {
        self.directory.path().file_name().unwrap().to_str().unwrap()
    }

    pub fn command(&self, action: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_vvmux"));
        command
            .env("APPDATA", self.directory.path())
            .args([action, "--target", self.name()]);
        command
    }

    pub fn resize(&self, columns: u16, rows: u16) {
        self.console.control.resize(columns, rows).unwrap();
    }
}

impl Drop for AttachedSession {
    fn drop(&mut self) {
        let _ = self.command("kill-session").output();
    }
}

pub struct Console {
    pub input: PtyInput,
    control: PtyControl,
    receiver: Option<Receiver<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
    terminal: Terminal,
}

impl Console {
    pub fn spawn(cwd: &Path) -> Self {
        // A launcher that started this test binary with CREATE_NEW_PROCESS_GROUP leaves Ctrl+C
        // disabled, and the ConPTY shell would inherit that. The vvmux server clears it in
        // prepare_server_process; do the same here so the direct test measures ConPTY alone.
        // SAFETY: a null handler with FALSE only re-enables default Ctrl+C processing.
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0) };
        Self::spawn_with_env(cwd, Vec::new())
    }

    pub fn spawn_with_env(cwd: &Path, mut environment: Vec<(String, String)>) -> Self {
        let shell =
            std::env::var_os("COMSPEC").unwrap_or_else(|| "C:\\Windows\\System32\\cmd.exe".into());
        environment.push(("PROMPT".into(), "VVMUX_CTRL_C_READY$G".into()));
        let parts =
            PtyProcess::spawn_argv(&shell, &["/D", "/Q"], cwd, 100, 30, &environment).unwrap();
        let mut reader = parts.reader;
        let (sender, receiver) = mpsc::sync_channel(64);
        let thread = std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 || sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            input: parts.input,
            control: parts.control,
            receiver: Some(receiver),
            reader: Some(thread),
            terminal: Terminal::new(30, 100, 100),
        }
    }

    pub fn text(&self) -> String {
        self.terminal.visible_text(0)
    }

    pub fn wait(&mut self, timeout: Duration, predicate: impl Fn(&Terminal) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate(&self.terminal) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match self.receiver.as_ref().unwrap().recv_timeout(remaining) {
                Ok(chunk) => {
                    self.terminal.feed(&chunk);
                }
                Err(_) => return false,
            }
        }
    }

    pub fn interrupt_ping(&mut self) {
        // Clear the old prompt so only a prompt printed after interruption can satisfy the test.
        // A single Enter avoids leaving an extra blank command queued behind ping.
        // Installer environments may omit System32 from PATH. Resolve ping explicitly and
        // clear PATH in this shell so both Ctrl+C tests exercise that environment.
        self.input
            .send(b"cls & set \"PATH=\" & \"%SystemRoot%\\System32\\ping.exe\" -n 30 127.0.0.1\r")
            .unwrap();
        assert!(
            self.wait(Duration::from_secs(10), |terminal| {
                let text = terminal.visible_text(0);
                text.contains("TTL=") && !text.contains(PROMPT)
            }),
            "ping did not start:\n{}",
            self.text()
        );
        self.input.send(b"\x03").unwrap();
        assert!(
            self.wait(Duration::from_secs(5), |terminal| {
                terminal.visible_text(0).contains(PROMPT)
            }),
            "Ctrl+C did not return to the shell prompt:\n{}",
            self.text()
        );
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.receiver.take();
        self.control.terminate_blocking();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn readiness_matches_rendered_text_across_conpty_redraws() {
    let mut terminal = Terminal::new(30, 100, 0);
    for byte in b"TTL=\x1b[?25l64\r\nVVMUX_CTRL_C_\x1b[?25hREADY>" {
        terminal.feed(&[*byte]);
    }
    let text = terminal.visible_text(0);
    assert!(text.contains("TTL=64"));
    assert!(text.contains(PROMPT));
}
