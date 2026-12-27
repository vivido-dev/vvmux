#![cfg(windows)]

use std::time::{Duration, Instant};

use serde_json::Value;

use super::windows_ctrl_c_support::AttachedSession;

#[test]
fn attached_split_panes_relayout_without_followup_input() {
    let session = AttachedSession::start("resize-probe-");
    let split = session
        .command("msg")
        .args(["split", "horizontal", "--pane-id", "1"])
        .output()
        .unwrap();
    assert!(
        split.status.success(),
        "split failed: {}",
        String::from_utf8_lossy(&split.stderr)
    );

    // Wait for the split of the 100-column host before changing its size.
    let initial = wait_for_width(&session, "initial split", |width| width < 60);

    // Only inspect over IPC from here. Any terminal input could wake a stalled client.
    session.resize(140, 30);
    wait_for_width(&session, "resize without input", |width| width > initial);
}

fn wait_for_width(session: &AttachedSession, phase: &str, predicate: impl Fn(u64) -> bool) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let inspect = session
            .command("msg")
            .args(["inspect", "--pane-id", "1"])
            .output()
            .unwrap();
        assert!(
            inspect.status.success(),
            "{phase}: inspect failed: {}",
            String::from_utf8_lossy(&inspect.stderr)
        );
        let value: Value = serde_json::from_slice(&inspect.stdout).unwrap();
        let width = value["pane"]["content_geometry"]["width"].as_u64().unwrap();
        if predicate(width) {
            return width;
        }
        assert!(
            Instant::now() < deadline,
            "{phase}: pane 1 stayed at {width} columns"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}
