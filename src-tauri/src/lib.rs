pub mod artifacts;
pub mod core;
pub mod diagnostics;
pub mod http;
pub mod input;
pub mod network_settings;
pub mod partial_export;
pub mod queue_settings;
pub mod storage;
pub mod task_manager;
mod tauri_api;

use std::sync::Arc;
use tauri::{Emitter, Manager};

// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let store = Arc::new(
                storage::TaskStore::new(app.path().app_data_dir()?)
                    .map_err(|error| std::io::Error::other(error.message))?,
            );
            store
                .recover_interrupted()
                .map_err(|error| std::io::Error::other(error.message))?;
            let handle = app.handle().clone();
            let events = Arc::new(move |snapshot: core::TaskSnapshot| {
                if let Err(error) = handle.emit("task-updated", snapshot) {
                    eprintln!("Unable to publish task update: {error}");
                }
            });
            app.manage(Arc::new(
                task_manager::TaskManager::new(store, events)
                    .map_err(|error| std::io::Error::other(error.message))?,
            ));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            greet,
            tauri_api::parse_download_input,
            tauri_api::get_download_defaults,
            tauri_api::get_global_proxy,
            tauri_api::set_global_proxy,
            tauri_api::get_queue_settings,
            tauri_api::set_queue_settings,
            tauri_api::get_download_queue,
            tauri_api::prioritize_task,
            tauri_api::pause_all_tasks,
            tauri_api::resume_all_tasks,
            tauri_api::choose_download_directory,
            tauri_api::create_http_task,
            tauri_api::list_tasks,
            tauri_api::get_task_diagnostics,
            tauri_api::cancel_task,
            tauri_api::pause_task,
            tauri_api::resume_task,
            tauri_api::retry_task,
            tauri_api::update_task_options,
            tauri_api::copy_task_source,
            tauri_api::delete_task,
            tauri_api::open_task_directory,
            tauri_api::export_incomplete_task
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
