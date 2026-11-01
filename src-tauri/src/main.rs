// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if arya_lib::run_document_worker_if_requested() {
        return;
    }
    if arya_lib::agent::run_bundle_smoke_if_requested() {
        return;
    }
    arya_lib::run()
}
