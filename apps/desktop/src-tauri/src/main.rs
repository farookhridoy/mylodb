#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "linux")]
    mylodb_desktop_lib::prepare_linux(); // before any other thread runs
    if mylodb_desktop_lib::is_background_run() {
        mylodb_desktop_lib::run_due_jobs()
    } else {
        mylodb_desktop_lib::run()
    }
}
