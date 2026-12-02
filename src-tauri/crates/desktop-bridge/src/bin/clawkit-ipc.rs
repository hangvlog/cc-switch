//! Independent IPC lifetimes let existing Codex connections survive a desktop update.
fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--clawkit-ipc-router") => clawkit_desktop_bridge::maybe_run_router(),
        Some("--clawkit-engine-relay") => clawkit_desktop_bridge::native::maybe_run_adapter(),
        _ => {}
    }
    std::process::exit(2);
}
