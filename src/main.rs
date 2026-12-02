#![windows_subsystem = "windows"]

mod audio;
mod crop;
mod media;
mod ui;
mod update;
mod wire;

fn main() {
    if update::run_worker() {
        return;
    }
    ui::run();
}
