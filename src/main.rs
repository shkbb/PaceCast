#![windows_subsystem = "windows"]

mod audio;
mod crop;
mod diagnostics;
mod fec;
mod media;
mod nat;
mod ui;
mod update;
mod wire;

fn main() {
    diagnostics::start();
    diagnostics::info!(
        "app",
        "started version={} arch={} pid={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        std::process::id()
    );
    if !update::run_worker() {
        ui::run();
    }
    diagnostics::info!("app", "exiting");
    diagnostics::finish();
}
