#![cfg(windows)]

use super::windows_ctrl_c_support::AttachedSession;

#[test]
fn ctrl_c_interrupts_pane_process_through_attached_session() {
    let mut session = AttachedSession::start("ctrlprobe-");
    session.console.interrupt_ping();
}
