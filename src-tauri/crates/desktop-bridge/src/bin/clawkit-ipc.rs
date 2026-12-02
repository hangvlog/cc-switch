//! Independent IPC lifetimes let existing Codex connections survive a desktop update.
fn main() {
    #[cfg(unix)]
    clawkit_desktop_bridge::run_ipc_helper();
    std::process::exit(2);
}
