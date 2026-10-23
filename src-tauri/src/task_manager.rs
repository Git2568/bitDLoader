//! 活动任务调度。历史保存在磁盘，只将当前活动任务留在内存。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::{mpsc, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::{
    core::*,
    diagnostics::{DiagnosticFinding, DiagnosticRecorder, FindingCertainty, TaskDiagnostics},
    http::{download_http_tracked, DownloadFailure, DownloadFileTracker, DownloadUpdate},
    input::validate_create_request,
    network_settings::GlobalProxySettings,
    storage::{mark_diagnostics_interrupted, TaskPage, TaskStore},
};

pub type TaskEventSink = Arc<dyn Fn(TaskSnapshot) + Send + Sync>;

struct ActiveTask {
    snapshot: TaskSnapshot,
    cancel: CancellationToken,
    last_saved: Instant,
    diagnostics: Arc<DiagnosticRecorder>,
    persistence_error: Option<TaskError>,
}

pub struct TaskManager {
    store: Arc<TaskStore>,
    active: Mutex<HashMap<String, ActiveTask>>,
    slots: Arc<Semaphore>,
    on_update: TaskEventSink,
}

fn error(code: TaskErrorCode, stage: TaskErrorStage, message: &str) -> TaskError {
    TaskError {
        code,
        stage,
        message: message.into(),
        detail: None,
        retryable: false,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl TaskManager {
    pub fn new(store: Arc<TaskStore>, on_update: TaskEventSink) -> Self {
        Self {
            store,
            active: Mutex::new(HashMap::new()),
            slots: Arc::new(Semaphore::new(3)),
            on_update,
        }
    }

    pub fn store(&self) -> &TaskStore {
        &self.store
    }

    pub fn snapshot(&self, id: &str) -> Result<TaskSnapshot, TaskError> {
        let active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Restoring,
                "无法读取任务",
            )
        })?;
        match active.get(id) {
            Some(task) => Ok(task.snapshot.clone()),
            None => self.store.load_task(&TaskId::new(id)),
        }
    }

    /// Editing a stopped task affects its next run, never a live transfer or
    /// an already saved file. The previous round's diagnostics stay intact.
    pub fn update_options(
        &self,
        id: &str,
        spec: TaskSpec,
        expected_revision: u64,
    ) -> Result<TaskSnapshot, TaskError> {
        let mut request = CreateTaskRequest { spec };
        validate_create_request(&mut request)?;
        let snapshot = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法修改任务选项",
                )
            })?;
            let previous = match active.get(id) {
                Some(task) => task.snapshot.clone(),
                None => self.store.load_task(&TaskId::new(id))?,
            };
            if !matches!(
                previous.status,
                TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Paused
            ) || !matches!(previous.spec.protocol, ProtocolSpec::Http { .. })
            {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "只能修改已失败、取消或中断的 HTTP 任务；运行中及已完成任务的选项只读",
                ));
            }
            if active
                .get(id)
                .is_some_and(|task| !is_terminal(task.snapshot.status))
            {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "任务仍在结束处理中，请稍后再打开选项",
                ));
            }
            if previous.revision != expected_revision {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "任务状态或选项已变化，请关闭后重新打开选项，避免覆盖较新的设置",
                ));
            }
            self.store.artifacts().remember_legacy(&previous)?;
            let mut updated = previous;
            updated.spec = request.spec;
            updated.revision = updated.revision.saturating_add(1);
            updated.updated_at_ms = now_ms();
            self.store.save_task(&updated)?;
            if let Some(task) = active.get_mut(id) {
                task.snapshot = updated.clone();
            }
            updated
        };
        (self.on_update)(snapshot.clone());
        Ok(snapshot)
    }

    pub fn create(
        self: &Arc<Self>,
        mut request: CreateTaskRequest,
    ) -> Result<TaskSnapshot, TaskError> {
        validate_create_request(&mut request)?;
        self.store
            .set_download_directory(&request.spec.target.directory)?;
        let snapshot =
            TaskSnapshot::new(TaskId::new(uuid::Uuid::new_v4().to_string()), request.spec);
        self.start(snapshot, None)
    }

    fn start(
        self: &Arc<Self>,
        snapshot: TaskSnapshot,
        expected_revision: Option<u64>,
    ) -> Result<TaskSnapshot, TaskError> {
        let token = CancellationToken::new();
        let diagnostics = Arc::new(DiagnosticRecorder::new(snapshot.id.clone(), &snapshot.spec));
        {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "任务管理器暂时不可用",
                )
            })?;
            if let Some(expected_revision) = expected_revision {
                // Recheck under the same lock as deletion and option editing.
                // A restart must never resurrect a deleted record or replace
                // options saved after the initial snapshot was read.
                let current = match active.get(snapshot.id.as_str()) {
                    Some(task) => task.snapshot.clone(),
                    None => self.store.load_task(&snapshot.id)?,
                };
                if current.revision != expected_revision
                    || !matches!(
                        current.status,
                        TaskStatus::Completed
                            | TaskStatus::Failed
                            | TaskStatus::Cancelled
                            | TaskStatus::Paused
                    )
                {
                    return Err(error(
                        TaskErrorCode::InvalidInput,
                        TaskErrorStage::Preparing,
                        "任务状态或选项已变化，请刷新后重新下载",
                    ));
                }
                self.store.artifacts().remember_legacy(&current)?;
            }
            if active.len() >= 128 && !active.contains_key(snapshot.id.as_str()) {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "活动任务或待保存记录已达上限，请稍后重试并检查本地存储",
                ));
            }
            if active
                .get(snapshot.id.as_str())
                .is_some_and(|task| !is_terminal(task.snapshot.status))
            {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "任务仍在结束处理中，请稍后再试",
                ));
            }
            self.store.start_task(&snapshot, &diagnostics.snapshot())?;
            active.insert(
                snapshot.id.0.clone(),
                ActiveTask {
                    snapshot: snapshot.clone(),
                    cancel: token.clone(),
                    last_saved: Instant::now(),
                    diagnostics: Arc::clone(&diagnostics),
                    persistence_error: None,
                },
            );
        }
        (self.on_update)(snapshot.clone());
        let manager = Arc::clone(self);
        let id = snapshot.id.clone();
        let spec = snapshot.spec.clone();
        tauri::async_runtime::spawn(async move {
            manager.run(id, spec, token, diagnostics).await;
        });
        Ok(snapshot)
    }

    pub fn list(&self, offset: usize, limit: usize) -> Result<TaskPage, TaskError> {
        self.flush_finished_history();
        let mut page = self.store.list_tasks(offset, limit)?;
        let active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Preparing,
                "无法读取活动任务",
            )
        })?;
        for item in &mut page.items {
            if let Some(current) = active.get(item.id.as_str()) {
                *item = current.snapshot.clone();
            }
        }
        Ok(page)
    }

    /// Full diagnostics are queried only for the expanded task, never emitted
    /// with every lightweight progress event or loaded with history pages.
    pub fn diagnostics(&self, id: &str) -> Result<Option<TaskDiagnostics>, TaskError> {
        // Hold the scheduling lock through disk reads so a retry cannot replace
        // the round between checking memory and reading persisted diagnostics.
        let active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Restoring,
                "无法读取下载过程",
            )
        })?;
        if let Some(task) = active.get(id) {
            let mut report = task.diagnostics.snapshot();
            if let Some(error) = &task.persistence_error {
                report.findings.push(DiagnosticFinding {
                    certainty: FindingCertainty::Confirmed,
                    code: "history_not_saved".into(),
                    title: "本地记录尚未完整保存".into(),
                    evidence: error.message.clone(),
                    suggestion: "最新记录暂留在内存；检查磁盘空间与权限。后台或刷新列表会重试保存，退出后可能丢失尚未保存的记录。".into(),
                });
            }
            return Ok(Some(report));
        }
        let task = self.store.load_task(&TaskId::new(id))?;
        let mut report = self.store.load_diagnostics(&task.id)?;
        if let Some(report) = &mut report {
            if report.finished_at_ms.is_none() {
                mark_diagnostics_interrupted(report);
                report.last_error = task.last_error;
            }
        }
        Ok(report)
    }

    pub fn cancel(&self, id: &str) -> Result<TaskSnapshot, TaskError> {
        let snapshot = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法取消任务",
                )
            })?;
            let Some(task) = active.get_mut(id) else {
                return self.store.load_task(&TaskId::new(id));
            };
            if is_terminal(task.snapshot.status) {
                return Ok(task.snapshot.clone());
            }
            task.cancel.cancel();
            task.snapshot.status = TaskStatus::Cancelling;
            task.snapshot.revision += 1;
            task.snapshot.updated_at_ms = now_ms();
            let snapshot = task.snapshot.clone();
            self.store.save_task(&snapshot)?;
            snapshot
        };
        (self.on_update)(snapshot.clone());
        Ok(snapshot)
    }

    pub fn retry(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, TaskError> {
        let cached = self
            .active
            .lock()
            .map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法读取待重新下载的任务",
                )
            })?
            .get(id)
            .map(|task| task.snapshot.clone());
        let previous = match cached {
            Some(snapshot) => snapshot,
            None => self.store.load_task(&TaskId::new(id))?,
        };
        if !matches!(
            previous.status,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Paused
        ) {
            return Err(error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "只能重新下载已完成、失败、取消或上次中断的任务",
            ));
        }
        let was_completed = previous.status == TaskStatus::Completed;
        let mut request = CreateTaskRequest {
            spec: previous.spec,
        };
        if was_completed {
            // A deliberate re-download keeps the finished file and claims a
            // fresh filename, even when the original run used fail-on-conflict.
            request.spec.options.file_conflict = FileConflictPolicy::Rename;
        }
        request.spec.options.start_paused = false;
        validate_create_request(&mut request)?;
        let mut snapshot = TaskSnapshot::new(previous.id, request.spec);
        snapshot.created_at_ms = previous.created_at_ms;
        snapshot.revision = previous.revision.saturating_add(1);
        self.start(snapshot, Some(previous.revision))
    }

    pub fn delete(&self, id: &str) -> Result<(), TaskError> {
        self.delete_with_files(id, false)
    }

    pub fn delete_with_files(&self, id: &str, delete_files: bool) -> Result<(), TaskError> {
        let mut active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Preparing,
                "无法移除任务记录",
            )
        })?;
        if active
            .get(id)
            .is_some_and(|task| !is_terminal(task.snapshot.status))
        {
            return Err(error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "请先取消任务，再移除记录",
            ));
        }
        if delete_files {
            let task = match active.get(id) {
                Some(task) => task.snapshot.clone(),
                None => self.store.load_task(&TaskId::new(id))?,
            };
            self.store.artifacts().delete_files(&task)?;
        }
        self.store.remove_task(&TaskId::new(id))?;
        active.remove(id);
        Ok(())
    }

    fn update(&self, id: &TaskId, update: DownloadUpdate) -> Result<(), TaskError> {
        let (snapshot, save) = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Downloading,
                    "无法更新任务进度",
                )
            })?;
            let Some(task) = active.get_mut(id.as_str()) else {
                return Ok(());
            };
            let changed = task.snapshot.status != update.status;
            if !task.cancel.is_cancelled() {
                task.snapshot.status = update.status;
            }
            task.snapshot.progress = TaskProgress {
                total_bytes: update.total_bytes,
                completed_bytes: update.completed_bytes,
                download_bytes_per_sec: update.download_bytes_per_sec,
                upload_bytes_per_sec: 0,
                eta_seconds: update.eta_seconds,
            };
            if let Some(name) = update.file_name {
                task.snapshot.spec.target.name = Some(name);
            }
            task.snapshot.protocol = ProtocolStatus::Http {
                active_connections: update.active_connections,
                range_supported: update.range_supported,
            };
            task.snapshot.revision += 1;
            task.snapshot.updated_at_ms = now_ms();
            let save = changed || task.last_saved.elapsed() >= Duration::from_secs(1);
            if save {
                task.last_saved = Instant::now();
            }
            (task.snapshot.clone(), save)
        };
        if save {
            self.store.save_task(&snapshot)?;
        }
        (self.on_update)(snapshot);
        Ok(())
    }

    async fn run(
        self: Arc<Self>,
        id: TaskId,
        spec: TaskSpec,
        cancel: CancellationToken,
        diagnostics: Arc<DiagnosticRecorder>,
    ) {
        let permit = tokio::select! {
            _ = cancel.cancelled() => { self.finish(&id, Err(DownloadFailure::Cancelled)); return; },
            result = self.slots.clone().acquire_owned() => result,
        };
        let Ok(_permit) = permit else {
            self.finish(
                &id,
                Err(DownloadFailure::Error(error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "下载调度器已停止",
                ))),
            );
            return;
        };
        // Resolve once after leaving the queue. Automatic retries keep the same
        // client and proxy; changing settings never reroutes an active transfer.
        let global_proxy = if matches!(spec.options.proxy, ProxyChoice::Inherit) {
            match self.store.proxy_settings() {
                Ok(settings) => settings,
                Err(failure) => {
                    self.finish(&id, Err(DownloadFailure::Error(failure)));
                    return;
                }
            }
        } else {
            GlobalProxySettings::default()
        };
        let (sender, mut receiver) = mpsc::channel(8);
        let mut checkpoint_timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(5),
        );
        checkpoint_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut checkpoint_job: Option<tokio::task::JoinHandle<Result<(), TaskError>>> = None;
        let outcome = {
            let files: Arc<dyn DownloadFileTracker> = self.store.artifacts().clone();
            let work = download_http_tracked(
                &spec,
                &id,
                &cancel,
                &sender,
                Arc::clone(&diagnostics),
                Some(files),
                global_proxy,
            );
            tokio::pin!(work);
            loop {
                tokio::select! {
                    result = &mut work => break result,
                    Some(update) = receiver.recv() => {
                        if let Err(failure) = self.update(&id, update) {
                            cancel.cancel();
                            // Let the engine flush/close its file handles before
                            // returning the metadata failure, including Windows.
                            break match work.as_mut().await {
                                // File commit may already have completed while
                                // its last progress record was being saved.
                                Ok(done) => Ok(done),
                                Err(DownloadFailure::Error(engine_error)) => Err(DownloadFailure::Error(engine_error)),
                                Err(DownloadFailure::Cancelled) => Err(DownloadFailure::Error(failure)),
                            };
                        }
                    }
                    _ = checkpoint_timer.tick() => {
                        if checkpoint_job.as_ref().is_some_and(|job| !job.is_finished()) {
                            continue;
                        }
                        if let Some(job) = checkpoint_job.take() {
                            self.checkpoint_finished(&id, job.await);
                        }
                        let store = Arc::clone(&self.store);
                        let report = diagnostics.snapshot();
                        checkpoint_job = Some(tokio::task::spawn_blocking(move || store.save_diagnostics(&report)));
                    }
                }
            }
        };
        // The producer may finish with buffered progress still pending. Consume
        // it so a short/failed transfer retains its most recent bytes and name.
        while let Ok(update) = receiver.try_recv() {
            if let Err(failure) = self.update(&id, update) {
                eprintln!("Unable to persist final progress: {}", failure.message);
            }
        }
        if let Some(job) = checkpoint_job {
            self.checkpoint_finished(&id, job.await);
        }
        self.finish(&id, outcome);
    }

    fn finish(&self, id: &TaskId, outcome: Result<crate::http::DownloadOutcome, DownloadFailure>) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        let Some(mut task) = active.remove(id.as_str()) else {
            return;
        };
        let measured = task.diagnostics.snapshot();
        task.snapshot.progress.completed_bytes = measured.metrics.completed_bytes;
        match outcome {
            Ok(done) => {
                task.snapshot.status = TaskStatus::Completed;
                task.snapshot.spec.target.name = Some(done.file_name);
                task.snapshot.progress.completed_bytes = done.completed_bytes;
                task.snapshot.progress.total_bytes = done.total_bytes;
                task.snapshot.last_error = None;
            }
            Err(DownloadFailure::Cancelled) => {
                task.snapshot.status = TaskStatus::Cancelled;
                task.snapshot.last_error = None;
            }
            Err(DownloadFailure::Error(failure)) => {
                task.snapshot.status = TaskStatus::Failed;
                task.snapshot.last_error = Some(failure);
            }
        }
        task.snapshot.progress.download_bytes_per_sec = 0;
        task.snapshot.progress.upload_bytes_per_sec = 0;
        task.snapshot.progress.eta_seconds = None;
        if let ProtocolStatus::Http {
            active_connections, ..
        } = &mut task.snapshot.protocol
        {
            *active_connections = 0;
        }
        task.snapshot.revision += 1;
        task.snapshot.updated_at_ms = now_ms();
        task.diagnostics
            .finish(task.snapshot.status, task.snapshot.last_error.clone());
        let saved = self
            .store
            .save_task(&task.snapshot)
            .and_then(|()| self.store.save_diagnostics(&task.diagnostics.snapshot()));
        let snapshot = task.snapshot.clone();
        if let Err(failure) = saved {
            // Never replace the real download error or completed status with a
            // cache error. The bounded scheduling map retains unsaved terminals.
            task.persistence_error = Some(failure);
            active.insert(id.0.clone(), task);
        }
        drop(active);
        (self.on_update)(snapshot);
    }

    fn checkpoint_finished(
        &self,
        id: &TaskId,
        result: Result<Result<(), TaskError>, tokio::task::JoinError>,
    ) {
        let failure = match result {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(_) => Some(error(
                TaskErrorCode::Storage,
                TaskErrorStage::Writing,
                "后台过程记录保存任务未能完成",
            )),
        };
        if let Ok(mut active) = self.active.lock() {
            if let Some(task) = active.get_mut(id.as_str()) {
                task.persistence_error = failure;
            }
        }
    }

    fn flush_finished_history(&self) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        // Retry a small batch per refresh; keep memory bounded by the same 128
        // entries used for live/queued tasks rather than caching all history.
        let candidates: Vec<_> = active
            .iter()
            .filter(|(_, task)| {
                task.persistence_error.is_some() && is_terminal(task.snapshot.status)
            })
            .take(4)
            .map(|(id, _)| id.clone())
            .collect();
        for id in candidates {
            let Some(task) = active.get(&id) else {
                continue;
            };
            let saved = self
                .store
                .save_task(&task.snapshot)
                .and_then(|()| self.store.save_diagnostics(&task.diagnostics.snapshot()));
            if saved.is_ok() {
                active.remove(&id);
            }
        }
    }
}

fn is_terminal(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled
    )
}
