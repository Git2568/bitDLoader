//! 桌面命令适配层，所有下载和任务状态由 Rust 维护。

use std::sync::Arc;
use tauri::{AppHandle, Manager, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::{
    core::*,
    diagnostics::TaskDiagnostics,
    input::{parse_download_input as parse_input, ParsedDownloadInput},
    network_settings::GlobalProxySettings,
    storage::TaskPage,
    task_manager::TaskManager,
};

type DownloadState<'a> = State<'a, Arc<TaskManager>>;

#[tauri::command]
pub async fn get_global_proxy(
    manager: DownloadState<'_>,
) -> Result<GlobalProxySettings, TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || manager.store().proxy_settings())
        .await
        .map_err(|_| api_error("读取代理设置未完成，请重试"))?
}

#[tauri::command]
pub async fn set_global_proxy(
    settings: GlobalProxySettings,
    manager: DownloadState<'_>,
) -> Result<GlobalProxySettings, TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || manager.store().set_proxy_settings(settings))
        .await
        .map_err(|_| api_error("保存代理设置未完成，请重试"))?
}

fn api_error(message: impl Into<String>) -> TaskError {
    TaskError {
        code: TaskErrorCode::Storage,
        stage: TaskErrorStage::Preparing,
        message: message.into(),
        detail: None,
        retryable: false,
    }
}

#[tauri::command]
pub fn parse_download_input(input: String) -> Result<ParsedDownloadInput, TaskError> {
    parse_input(&input)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadDefaults {
    directory: String,
    max_retries: u32,
}

#[tauri::command]
pub async fn get_download_defaults(
    app: AppHandle,
    manager: DownloadState<'_>,
) -> Result<DownloadDefaults, TaskError> {
    let directory = manager
        .store()
        .download_directory()?
        .or_else(|| app.path().download_dir().ok())
        .or_else(|| {
            app.path()
                .home_dir()
                .ok()
                .map(|path| path.join("Downloads"))
        })
        .ok_or_else(|| api_error("无法确定默认下载目录，请手动填写"))?;
    Ok(DownloadDefaults {
        directory: directory.to_string_lossy().into_owned(),
        max_retries: 2,
    })
}

#[tauri::command]
pub async fn choose_download_directory(app: AppHandle) -> Result<Option<String>, TaskError> {
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_title("选择下载目录")
            .blocking_pick_folder()
            .map(|path| {
                path.into_path()
                    .map(|path| path.to_string_lossy().into_owned())
                    .map_err(|_| api_error("请选择本地文件夹"))
            })
            .transpose()
    })
    .await
    .map_err(|_| api_error("目录选择窗口未能正常完成"))?
}

#[tauri::command]
pub async fn create_http_task(
    request: CreateTaskRequest,
    manager: DownloadState<'_>,
) -> Result<TaskSnapshot, TaskError> {
    manager.inner().create(request)
}

#[tauri::command]
pub async fn list_tasks(
    offset: usize,
    limit: usize,
    manager: DownloadState<'_>,
) -> Result<TaskPage, TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || manager.list(offset, limit))
        .await
        .map_err(|_| api_error("读取任务列表的后台任务未能完成"))?
}

#[tauri::command]
pub async fn get_task_diagnostics(
    id: String,
    manager: DownloadState<'_>,
) -> Result<Option<TaskDiagnostics>, TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || manager.diagnostics(&id))
        .await
        .map_err(|_| api_error("读取下载详情的后台任务未能完成"))?
}

#[tauri::command]
pub async fn cancel_task(
    id: String,
    manager: DownloadState<'_>,
) -> Result<TaskSnapshot, TaskError> {
    manager.cancel(&id)
}

#[tauri::command]
pub async fn retry_task(id: String, manager: DownloadState<'_>) -> Result<TaskSnapshot, TaskError> {
    manager.inner().retry(&id)
}

#[tauri::command]
pub async fn update_task_options(
    id: String,
    spec: TaskSpec,
    expected_revision: u64,
    manager: DownloadState<'_>,
) -> Result<TaskSnapshot, TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || {
        manager.update_options(&id, spec, expected_revision)
    })
    .await
    .map_err(|_| api_error("保存任务选项的后台任务未能完成"))?
}

#[tauri::command]
pub async fn copy_task_source(
    id: String,
    app: AppHandle,
    manager: DownloadState<'_>,
) -> Result<(), TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || {
        let task = manager.snapshot(&id)?;
        let text = match task.spec.protocol {
            ProtocolSpec::Http { url, .. } => url,
            ProtocolSpec::Bt {
                source: BtSource::Magnet { uri },
                ..
            } => uri,
            ProtocolSpec::Bt {
                source: BtSource::TorrentFile { .. },
                ..
            } => {
                return Err(TaskError {
                    code: TaskErrorCode::InvalidInput,
                    stage: TaskErrorStage::Preparing,
                    message: "此任务只有种子文件路径，尚未解析出可复制的磁力链".into(),
                    detail: None,
                    retryable: false,
                });
            }
        };
        app.clipboard().write_text(text).map_err(|_| TaskError {
            code: TaskErrorCode::Internal,
            stage: TaskErrorStage::Preparing,
            message: "无法写入系统剪贴板，请稍后重试".into(),
            detail: None,
            retryable: true,
        })
    })
    .await
    .map_err(|_| api_error("复制链接的后台任务未能完成"))?
}

#[tauri::command]
pub async fn delete_task(
    id: String,
    delete_files: Option<bool>,
    manager: DownloadState<'_>,
) -> Result<(), TaskError> {
    let manager = Arc::clone(manager.inner());
    tauri::async_runtime::spawn_blocking(move || {
        manager.delete_with_files(&id, delete_files.unwrap_or(false))
    })
    .await
    .map_err(|_| api_error("删除任务未完成，请重试"))?
}

#[tauri::command]
pub async fn open_task_directory(
    id: String,
    app: AppHandle,
    manager: DownloadState<'_>,
) -> Result<(), TaskError> {
    let task = manager.store().load_task(&TaskId::new(id))?;
    app.opener()
        .open_path(
            task.spec.target.directory.to_string_lossy().as_ref(),
            None::<&str>,
        )
        .map_err(|_| api_error("无法打开保存目录，请检查目录是否存在"))
}
