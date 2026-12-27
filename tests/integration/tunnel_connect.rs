//! End-to-end tests for `vvmux cloud enroll` and `vvmux serve --connect`
//! (VVTUN/2), against an in-process harness server.
//!
//! These exercise the real binary: enrollment over plain HTTP, the control
//! tunnel handshake with the Ed25519 signature, `machine_status`, leg dialing, a
//! real VVWS session through a tunnel leg, ticket rejection, tunnel loss, and
//! session survival.

use crate::common;

use std::io::Write as _;
use std::process::Stdio;
use std::time::Duration;

use common::{ClientControl, LegSocket, TunnelHarness};
use futures_util::{SinkExt, StreamExt};
use tokio::time::timeout;

fn private_directory(path: &std::path::Path) {
    std::fs::create_dir_all(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

/// Create a collision-safe runtime whose Unix socket names fit macOS `sockaddr_un::sun_path`.
fn short_runtime_directory() -> tempfile::TempDir {
    let mut builder = tempfile::Builder::new();
    builder.prefix("vvt-");
    #[cfg(unix)]
    let directory = builder.tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let directory = builder.tempdir().unwrap();
    private_directory(directory.path());
    directory
}

struct DetachedSession<'a> {
    runtime: &'a std::path::Path,
    name: &'a str,
}

impl<'a> DetachedSession<'a> {
    fn start(runtime: &'a std::path::Path) -> Self {
        // Windows pipes are scoped to the user, not the temporary runtime directory.
        let name = runtime.file_name().unwrap().to_str().unwrap();
        let mut command = common::vvmux_command(runtime);
        #[cfg(windows)]
        command.envs(common::windows_session_environment(runtime));
        let created = command.args(["new", "-s", name, "-d"]).output().unwrap();
        assert!(
            created.status.success(),
            "session creation failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        Self { runtime, name }
    }

    fn instance(&self) -> String {
        let listed = common::vvmux_command(self.runtime)
            .args(["list", "--json"])
            .output()
            .unwrap();
        assert!(
            listed.status.success(),
            "session listing failed: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        let listing: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
        let session = listing["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == self.name)
            .expect("tunnel session missing from listing");
        assert_eq!(
            session["responsive"], true,
            "tunnel session stopped responding"
        );
        session["instance_nonce"].as_str().unwrap().to_owned()
    }
}

impl Drop for DetachedSession<'_> {
    fn drop(&mut self) {
        let runtime = self.runtime;
        let name = self.name;
        let stopped = common::vvmux_command(runtime)
            .args(["kill-session", "--target", name])
            .output();
        if std::thread::panicking() {
            return;
        }
        let stopped = stopped.unwrap();
        assert!(
            stopped.status.success(),
            "session shutdown failed: {}",
            String::from_utf8_lossy(&stopped.stderr)
        );

        #[cfg(unix)]
        {
            let runtime_state = runtime.join("vvmux");
            for _ in 0..100 {
                if std::fs::read_dir(&runtime_state)
                    .is_ok_and(|mut entries| entries.next().is_none())
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("session {name} did not remove its runtime artifacts after shutdown");
        }
    }
}

fn enroll_machine(
    harness: &TunnelHarness,
    runtime: &std::path::Path,
    identity: &std::path::Path,
    code: &str,
) -> std::process::Output {
    let mut child = common::vvmux_command(runtime)
        .args(["cloud", "enroll"])
        .arg("--server")
        .arg(harness.enroll_url())
        .args(["--code-file", "-"])
        .arg("--identity-file")
        .arg(identity)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The code is supplied only after process creation, and never through argv
    // or the environment. Linux lets this integration test verify the actual
    // kernel-visible process records rather than merely inspecting Command.
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::fs::read(format!("/proc/{}/cmdline", child.id())).unwrap();
        let environ = std::fs::read(format!("/proc/{}/environ", child.id())).unwrap();
        assert!(
            !cmdline
                .windows(code.len())
                .any(|window| window == code.as_bytes())
        );
        assert!(
            !environ
                .windows(code.len())
                .any(|window| window == code.as_bytes())
        );
    };

    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{code}").unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn enroll_identity(
    harness: &TunnelHarness,
    runtime: &std::path::Path,
) -> (String, std::path::PathBuf) {
    let identity = runtime.join("cloud-identity.json");
    let enroll = enroll_machine(harness, runtime, &identity, "test-code");
    assert!(
        enroll.status.success(),
        "enroll failed: {}",
        String::from_utf8_lossy(&enroll.stderr)
    );
    let machine_id = {
        let output = String::from_utf8_lossy(&enroll.stdout);
        assert!(
            output.contains(&format!(
                "vvmux serve --connect {} --acknowledge-content-visible-gateway",
                harness.enroll_url()
            )),
            "enrollment printed an unusable connect command: {output}"
        );
        output
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("enrolled machine "))
            .and_then(|line| line.split_whitespace().next())
            .expect("enroll printed the machine id")
            .to_owned()
    };
    assert!(
        harness.registered_key(&machine_id).is_some(),
        "harness did not record the enrolled key"
    );
    (machine_id, identity)
}

fn start_gateway(
    harness: &TunnelHarness,
    runtime: &std::path::Path,
    identity: &std::path::Path,
) -> std::process::Child {
    common::vvmux_command(runtime)
        .args(["serve", "--connect"])
        .arg(harness.enroll_url())
        .arg("--identity-file")
        .arg(identity)
        .args(["--tunnel-heartbeat-ms", "250"])
        .args(["--tunnel-miss-limit", "3"])
        .args(["--tunnel-handshake-timeout-ms", "250"])
        .spawn()
        .unwrap()
}

/// Enroll a machine and start its gateway in connect mode.
fn enroll_and_connect(
    harness: &TunnelHarness,
    runtime: &std::path::Path,
) -> (String, std::process::Child) {
    let (machine_id, identity) = enroll_identity(harness, runtime);
    let gateway = start_gateway(harness, runtime, &identity);
    (machine_id, gateway)
}

async fn complete_leg_hello(leg: &mut LegSocket) {
    leg.sink
        .send(axum::extract::ws::Message::Text(
            r#"{"type":"hello","protocol":1,"auth":"tunnel"}"#.into(),
        ))
        .await
        .unwrap();
    let message = timeout(Duration::from_secs(10), leg.stream.next())
        .await
        .expect("no hello reply")
        .expect("leg closed during hello")
        .expect("leg hello failed");
    let axum::extract::ws::Message::Text(text) = message else {
        panic!("expected text hello reply");
    };
    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(value["type"], "hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enroll_then_tunnel_authenticates_and_reports_status() {
    let runtime = std::env::temp_dir().join(format!("vvmux-tun-auth-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    let (_machine_id, mut gateway) = enroll_and_connect(&harness, &runtime);

    let status = timeout(Duration::from_secs(10), harness.next_control())
        .await
        .expect("no machine_status")
        .expect("tunnel closed before machine_status");
    let ClientControl::MachineStatus {
        vvmux_version,
        vvws_protocol,
        capabilities,
    } = status
    else {
        panic!("expected machine_status, got {status:?}");
    };
    assert_eq!(vvws_protocol, 1);
    assert!(!vvmux_version.is_empty());
    assert!(
        capabilities.iter().any(|cap| cap == "tunnel-attached-v1"),
        "tunnel capabilities were {capabilities:?}"
    );
    assert!(!capabilities.iter().any(|cap| cap == "session-kill-v1"));

    gateway.kill().unwrap();
    gateway.wait().unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_preflights_identity_and_uses_the_correct_http_authority() {
    let runtime =
        std::env::temp_dir().join(format!("vvmux-tun-enroll-preflight-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    let identity = runtime.join("cloud-identity.json");
    std::fs::write(&identity, "existing").unwrap();
    let code_file = runtime.join("enrollment-code");
    std::fs::write(&code_file, "test-code\n").unwrap();

    let refused = common::vvmux_command(&runtime)
        .args(["cloud", "enroll"])
        .arg("--server")
        .arg(harness.enroll_url())
        .arg("--code-file")
        .arg(&code_file)
        .arg("--identity-file")
        .arg(&identity)
        .output()
        .unwrap();
    assert!(!refused.status.success());
    assert!(
        harness.last_enrollment_host().is_none(),
        "existing identity still reached enrollment server"
    );

    std::fs::remove_file(&identity).unwrap();
    let enrolled = enroll_machine(&harness, &runtime, &identity, "test-code");
    assert!(
        enrolled.status.success(),
        "one-use code was consumed by preflight failure"
    );
    let expected_host = format!("127.0.0.1:{}", harness.addr.port());
    assert_eq!(
        harness.last_enrollment_host().as_deref(),
        Some(expected_host.as_str())
    );

    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enrollment_rejects_a_machine_id_for_another_key_and_removes_reservation() {
    let runtime = std::env::temp_dir().join(format!("vvmux-tun-enroll-id-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    harness.set_enrollment_machine_id_override("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA");
    let identity = runtime.join("cloud-identity.json");
    let output = enroll_machine(&harness, &runtime, &identity, "test-code");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("different public key"),
        "stderr was {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !identity.exists(),
        "failed enrollment left a reserved identity file"
    );
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_initial_challenge_timeout_reconnects() {
    let runtime = std::env::temp_dir().join(format!(
        "vvmux-tun-challenge-timeout-{}",
        std::process::id()
    ));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    harness.set_challenge_enabled(false);
    let (_machine_id, identity) = enroll_identity(&harness, &runtime);
    let mut gateway = start_gateway(&harness, &runtime, &identity);

    timeout(Duration::from_secs(4), async {
        while harness.control_attempts() < 2 {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("gateway did not reconnect after the initial challenge timeout");

    gateway.kill().unwrap();
    gateway.wait().unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_upgrade_honors_retry_after() {
    let runtime =
        std::env::temp_dir().join(format!("vvmux-tun-retry-after-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    let (_machine_id, identity) = enroll_identity(&harness, &runtime);
    harness.reject_next_control(1);
    let mut gateway = start_gateway(&harness, &runtime, &identity);

    let status = timeout(Duration::from_secs(5), harness.next_control())
        .await
        .expect("gateway did not reconnect after Retry-After")
        .expect("control tunnel closed");
    assert!(matches!(status, ClientControl::MachineStatus { .. }));
    let attempts = harness.control_attempt_times();
    assert!(attempts.len() >= 2);
    assert!(
        attempts[1].duration_since(attempts[0]) >= Duration::from_millis(900),
        "Retry-After was not honored: {:?}",
        attempts[1].duration_since(attempts[0])
    );

    gateway.kill().unwrap();
    gateway.wait().unwrap();
    gateway.wait().unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signature_from_the_wrong_deployment_is_rejected() {
    let runtime = std::env::temp_dir().join(format!("vvmux-tun-t5-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;

    // Challenge with a hostname that is not the gateway's: the gateway signs
    // the hostname it connected to, so the signature must not verify.
    harness.set_hostname("attacker.example");
    let (_machine_id, mut gateway) = enroll_and_connect(&harness, &runtime);

    // The harness rejects the auth; the gateway reconnects. The harness keeps
    // challenging with the wrong hostname, so no machine_status ever arrives.
    let status = timeout(Duration::from_secs(3), harness.next_control()).await;
    assert!(
        status.is_err(),
        "a wrong-hostname signature must never authenticate"
    );

    gateway.kill().unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tunnel_leg_drives_a_real_session() {
    let runtime = short_runtime_directory();
    let harness = TunnelHarness::start("test-code").await;

    // Create a detached session in the same runtime as the gateway.
    let session = DetachedSession::start(runtime.path());

    let (_machine_id, mut gateway) = enroll_and_connect(&harness, runtime.path());
    let status = timeout(Duration::from_secs(10), harness.next_control())
        .await
        .expect("no machine_status")
        .expect("tunnel closed");
    assert!(matches!(status, ClientControl::MachineStatus { .. }));

    // Open a VVWS leg.
    harness.open_leg(1, "vvws", Vec::new());
    let mut leg = harness.accept_leg(1).await;

    // The tunnel hello form, then attach to the real session.
    leg.sink
        .send(axum::extract::ws::Message::Text(
            r#"{"type":"hello","protocol":1,"auth":"tunnel"}"#.into(),
        ))
        .await
        .unwrap();

    let hello = timeout(Duration::from_secs(10), leg.stream.next())
        .await
        .expect("no hello reply")
        .expect("leg closed")
        .expect("leg error");
    let axum::extract::ws::Message::Text(hello) = hello else {
        panic!("expected a text hello reply");
    };
    let hello: serde_json::Value = serde_json::from_str(&hello).unwrap();
    assert_eq!(hello["type"], "hello");
    assert!(
        hello["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cap| cap == "tunnel-attached-v1")
    );
    assert_eq!(hello["vivid"]["wire_version"], "1.5");

    leg.sink
        .send(axum::extract::ws::Message::Text(
            serde_json::json!({
                "type": "attach", "request_id": 1, "name": session.name,
                "display": {"columns": 80, "rows": 24, "cell_width": 9, "cell_height": 18},
                "takeover": true, "vivid": false
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

    let mut attached = false;
    let mut got_render = false;
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => panic!("no attached/render over the tunnel leg"),
            message = leg.stream.next() => {
                let Some(Ok(message)) = message else { panic!("leg closed early") };
                match message {
                    axum::extract::ws::Message::Text(text) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        assert_ne!(value["type"], "error", "attach error: {value}");
                        if value["type"] == "attached" {
                            assert_eq!(value["name"], session.name);
                            attached = true;
                        }
                    }
                    axum::extract::ws::Message::Binary(_) => got_render = true,
                    _ => {}
                }
                if attached && got_render {
                    break;
                }
            }
        }
    }
    assert!(attached, "never attached");

    // Terminal input through the leg reaches a real shell.
    leg.sink
        .send(axum::extract::ws::Message::Binary(
            "echo tunnel-ok\r".as_bytes().to_vec().into(),
        ))
        .await
        .unwrap();
    let echoed = timeout(Duration::from_secs(10), async {
        loop {
            match leg.stream.next().await {
                Some(Ok(axum::extract::ws::Message::Binary(bytes))) => {
                    if bytes.windows(b"tunnel-ok".len()).any(|w| w == b"tunnel-ok") {
                        return true;
                    }
                }
                Some(Ok(_)) => {}
                _ => return false,
            }
        }
    })
    .await
    .expect("no echo through the leg");
    assert!(echoed, "terminal input did not reach the shell");

    // Clean detach.
    leg.sink
        .send(axum::extract::ws::Message::Text(
            r#"{"type":"detach"}"#.into(),
        ))
        .await
        .unwrap();
    let detached = timeout(Duration::from_secs(10), async {
        loop {
            match leg.stream.next().await {
                Some(Ok(axum::extract::ws::Message::Text(text))) => {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["type"] == "detached" {
                        return true;
                    }
                }
                Some(Ok(_)) => {}
                _ => return false,
            }
        }
    })
    .await
    .expect("no detached");
    assert!(detached, "never detached");

    gateway.kill().unwrap();
    gateway.wait().unwrap();
}

#[test]
fn obsolete_hosted_webtransport_is_rejected_before_connecting() {
    let output = common::vvmux_command(&std::env::temp_dir())
        .args([
            "serve",
            "--connect",
            "https://vvmux.example",
            "--tunnel-carrier",
            "webtransport",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid value"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_leg_ticket_is_refused_and_reported() {
    let runtime = std::env::temp_dir().join(format!("vvmux-tun-tick-{}", std::process::id()));
    private_directory(&runtime);
    let harness = TunnelHarness::start("test-code").await;
    let (_machine_id, mut gateway) = enroll_and_connect(&harness, &runtime);
    let status = timeout(Duration::from_secs(10), harness.next_control())
        .await
        .expect("no machine_status");
    assert!(matches!(status, Some(ClientControl::MachineStatus { .. })));

    harness.open_leg_bad_ticket(7, "vvws");
    let failed = timeout(Duration::from_secs(10), harness.next_control())
        .await
        .expect("no leg_failed")
        .expect("tunnel closed");
    let ClientControl::LegFailed { leg_id, code } = failed else {
        panic!("expected leg_failed, got {failed:?}");
    };
    assert_eq!(leg_id, 7);
    assert_eq!(code, "ticket_rejected");

    gateway.kill().unwrap();
    gateway.wait().unwrap();
    let _ = std::fs::remove_dir_all(&runtime);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn duplicate_leg_id_is_source_scoped_and_close_releases_only_its_attachment() {
    let runtime_a =
        std::env::temp_dir().join(format!("vvmux-tun-duplicate-a-{}", std::process::id()));
    let runtime_b =
        std::env::temp_dir().join(format!("vvmux-tun-duplicate-b-{}", std::process::id()));
    private_directory(&runtime_a);
    private_directory(&runtime_b);
    let harness_a = TunnelHarness::start("test-code").await;
    let harness_b = TunnelHarness::start("test-code").await;
    let (_machine_a, mut gateway_a) = enroll_and_connect(&harness_a, &runtime_a);
    let (_machine_b, mut gateway_b) = enroll_and_connect(&harness_b, &runtime_b);
    assert!(matches!(
        timeout(Duration::from_secs(10), harness_a.next_control()).await,
        Ok(Some(ClientControl::MachineStatus { .. }))
    ));
    assert!(matches!(
        timeout(Duration::from_secs(10), harness_b.next_control()).await,
        Ok(Some(ClientControl::MachineStatus { .. }))
    ));

    // Two independent tunnel generations deliberately reuse the same numeric
    // leg ID. The duplicate is injected only into owner A.
    harness_a.open_leg(9, "vvws", Vec::new());
    harness_b.open_leg(9, "vvws", Vec::new());
    let mut leg_a = harness_a.accept_leg(9).await;
    let mut leg_b = harness_b.accept_leg(9).await;
    harness_a.open_leg(9, "vvws", Vec::new());
    let failure = timeout(Duration::from_secs(10), harness_a.next_control())
        .await
        .expect("duplicate leg was not rejected")
        .expect("owner A control tunnel closed");
    assert!(matches!(
        failure,
        ClientControl::LegFailed { leg_id: 9, ref code } if code == "invalid_request"
    ));

    // The original A leg and the same-numbered B leg both remain usable.
    complete_leg_hello(&mut leg_a).await;
    complete_leg_hello(&mut leg_b).await;

    harness_a.close_leg(9);
    timeout(Duration::from_secs(10), leg_a.stream.next())
        .await
        .expect("closing owner A's leg did not tear it down");

    // Owner B's next valid request must still work after A's scoped failure and
    // teardown.
    leg_b
        .sink
        .send(axum::extract::ws::Message::Text(
            r#"{"type":"list_sessions","request_id":41}"#.into(),
        ))
        .await
        .unwrap();
    let reply = timeout(Duration::from_secs(10), leg_b.stream.next())
        .await
        .expect("owner B stopped responding")
        .expect("owner B leg closed")
        .expect("owner B leg failed");
    let axum::extract::ws::Message::Text(reply) = reply else {
        panic!("expected owner B sessions reply");
    };
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["type"], "sessions");
    assert_eq!(reply["request_id"], 41);

    gateway_a.kill().unwrap();
    gateway_b.kill().unwrap();
    gateway_a.wait().unwrap();
    gateway_b.wait().unwrap();
    let _ = std::fs::remove_dir_all(&runtime_a);
    let _ = std::fs::remove_dir_all(&runtime_b);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tunnel_loss_reconnects_and_sessions_survive() {
    let runtime = short_runtime_directory();
    let harness = TunnelHarness::start("test-code").await;

    let session = DetachedSession::start(runtime.path());
    let instance = session.instance();

    let (_machine_id, mut gateway) = enroll_and_connect(&harness, runtime.path());
    let status = timeout(Duration::from_secs(10), harness.next_control())
        .await
        .expect("no first machine_status");
    assert!(matches!(status, Some(ClientControl::MachineStatus { .. })));

    // Drop the control tunnel. The gateway must reconnect within the backoff
    // window (cap 1 s) and the session daemon must survive the whole thing.
    harness.drop_control();
    let second = timeout(Duration::from_secs(15), harness.next_control())
        .await
        .expect("no reconnect")
        .expect("tunnel never re-established");
    assert!(
        matches!(second, ClientControl::MachineStatus { .. }),
        "expected a second machine_status after reconnect"
    );

    assert_eq!(
        session.instance(),
        instance,
        "tunnel loss replaced the session"
    );

    gateway.kill().unwrap();
    gateway.wait().unwrap();
}

/// The gateway must refuse `ws://` to a non-loopback host before connecting.
#[test]
fn connect_rejects_plain_ws_across_a_host_boundary() {
    let mut command = common::vvmux_command(&std::env::temp_dir());
    command
        .args(["serve", "--connect"])
        .arg("ws://vvmux.example/t/v2/control");
    let output = command.output().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("loopback development only"),
        "stderr was: {stderr}"
    );
}

#[test]
fn public_connect_requires_content_visibility_acknowledgement() {
    let runtime = std::env::temp_dir().join(format!("vvmux-tun-ack-{}", std::process::id()));
    private_directory(&runtime);
    let output = common::vvmux_command(&runtime)
        .args(["serve", "--connect", "https://vvmux.example"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--acknowledge-content-visible-gateway"),
        "stderr was: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&runtime);
}
