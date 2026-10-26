//! 活动任务调度。历史保存在磁盘，只将当前活动任务留在内存。

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    core::*,
    diagnostics::{DiagnosticFinding, DiagnosticRecorder, FindingCertainty, TaskDiagnostics},
    http::{resume, DownloadFailure, DownloadUpdate},
    input::validate_create_request,
    network_settings::GlobalProxySettings,
    queue_settings::QueueSettings,
    storage::{mark_diagnostics_interrupted, TaskPage, TaskStore},
};

pub type TaskEventSink = Arc<dyn Fn(TaskSnapshot) + Send + Sync>;
type ReadyTask = (TaskSnapshot, CancellationToken, Arc<DiagnosticRecorder>);

struct ActiveTask {
    snapshot: TaskSnapshot,
    cancel: CancellationToken,
    pause_requested: bool,
    last_saved: Instant,
    diagnostics: Arc<DiagnosticRecorder>,
    persistence_error: Option<TaskError>,
    started: bool,
    queue_order: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadQueue {
    pub running: Vec<TaskSnapshot>,
    pub waiting: Vec<TaskSnapshot>,
    pub max_concurrent_downloads: usize,
}

#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchResult {
    pub changed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

impl BatchResult {
    fn failure(&mut self, id: &str, failure: TaskError) {
        self.failed += 1;
        if self.errors.len() < 20 {
            self.errors.push(format!("{id}: {}", failure.message));
        }
    }
}

/// Freeze admission for a batch, so pausing a worker cannot start the next one,
/// and resume-all can establish creation order before any worker is launched.
struct DispatchHold<'a>(&'a Arc<TaskManager>);

impl Drop for DispatchHold<'_> {
    fn drop(&mut self) {
        self.0.dispatch_holds.fetch_sub(1, Ordering::SeqCst);
        self.0.dispatch();
    }
}

pub struct TaskManager {
    store: Arc<TaskStore>,
    active: Mutex<HashMap<String, ActiveTask>>,
    max_concurrent: AtomicUsize,
    dispatch_holds: AtomicUsize,
    bulk_lock: Mutex<()>,
    on_update: TaskEventSink,
    exports: Mutex<HashSet<String>>,
}

struct ExportLease<'a> {
    manager: &'a TaskManager,
    id: String,
}

impl Drop for ExportLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut exports) = self.manager.exports.lock() {
            exports.remove(&self.id);
        }
    }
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
    pub fn new(store: Arc<TaskStore>, on_update: TaskEventSink) -> Result<Self, TaskError> {
        let settings = store.queue_settings()?;
        Ok(Self {
            store,
            active: Mutex::new(HashMap::new()),
            max_concurrent: AtomicUsize::new(settings.max_concurrent_downloads),
            dispatch_holds: AtomicUsize::new(0),
            bulk_lock: Mutex::new(()),
            on_update,
            exports: Mutex::new(HashSet::new()),
        })
    }

    pub fn store(&self) -> &TaskStore {
        &self.store
    }

    /// Caller holds the active-task lock, the common mutation/admission gate.
    fn ensure_not_exporting(&self, id: &str) -> Result<(), TaskError> {
        let exports = self
            .exports
            .lock()
            .map_err(|_| crate::partial_export::export_error("无法读取导出状态"))?;
        if exports.contains(id) {
            return Err(crate::partial_export::export_error(
                "任务正在导出，请等待导出结束",
            ));
        }
        Ok(())
    }

    /// Runs on the blocking pool. Waiting never holds the scheduling lock.
    pub fn export_incomplete(
        self: &Arc<Self>,
        id: &str,
        destination: &Path,
    ) -> Result<crate::partial_export::PartialExport, TaskError> {
        let previous = self.snapshot(id)?;
        if !matches!(previous.spec.protocol, ProtocolSpec::Http { .. }) {
            return Err(crate::partial_export::export_error(
                "暂不支持导出 BT 未完成文件",
            ));
        }
        if matches!(
            previous.status,
            TaskStatus::Queued
                | TaskStatus::Preparing
                | TaskStatus::Downloading
                | TaskStatus::Verifying
        ) {
            self.pause(id)?;
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        let (snapshot, checkpoint, _lease) = loop {
            let active = self
                .active
                .lock()
                .map_err(|_| crate::partial_export::export_error("无法读取任务状态"))?;
            let snapshot = match active.get(id) {
                Some(task) => task.snapshot.clone(),
                None => self.store.load_task(&TaskId::new(id))?,
            };
            let stopping = active.get(id).is_some_and(|task| task.started)
                || snapshot.status == TaskStatus::Pausing;
            if stopping {
                if snapshot.status != TaskStatus::Pausing {
                    return Err(crate::partial_export::export_error(
                        "任务状态已变化，请等待任务停止后重试导出",
                    ));
                }
                drop(active);
                if Instant::now() >= deadline {
                    return Err(crate::partial_export::export_error(
                        "任务仍在暂停收尾，请等待停止后重试导出",
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            if !matches!(snapshot.status, TaskStatus::Paused | TaskStatus::Failed) {
                return Err(crate::partial_export::export_error(
                    "只能导出已暂停或失败任务中的未完成数据",
                ));
            }
            let mut exports = self
                .exports
                .lock()
                .map_err(|_| crate::partial_export::export_error("无法读取导出状态"))?;
            if exports.contains(id) {
                return Err(crate::partial_export::export_error(
                    "任务正在导出，请稍后重试",
                ));
            }
            let checkpoint = self.store.load_resume(&snapshot.id)?.ok_or_else(|| {
                crate::partial_export::export_error("当前任务没有可导出的可靠断点")
            })?;
            exports.insert(id.to_owned());
            break (
                snapshot,
                checkpoint,
                ExportLease {
                    manager: self,
                    id: id.to_owned(),
                },
            );
        };
        crate::partial_export::export_prefix(&checkpoint, &snapshot, &self.store, destination)
    }

    fn hold_dispatch(self: &Arc<Self>) -> Result<DispatchHold<'_>, TaskError> {
        let _active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Preparing,
                "无法调整下载队列",
            )
        })?;
        self.dispatch_holds.fetch_add(1, Ordering::SeqCst);
        Ok(DispatchHold(self))
    }

    pub fn set_queue_settings(
        self: &Arc<Self>,
        settings: QueueSettings,
    ) -> Result<QueueSettings, TaskError> {
        let saved = {
            // Serialize persistence and the live limit with worker admission.
            let _active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法更新下载队列设置",
                )
            })?;
            let saved = self.store.set_queue_settings(settings)?;
            self.max_concurrent
                .store(saved.max_concurrent_downloads, Ordering::SeqCst);
            saved
        };
        self.dispatch();
        Ok(saved)
    }

    pub fn queue(&self) -> Result<DownloadQueue, TaskError> {
        let active = self.active.lock().map_err(|_| {
            error(
                TaskErrorCode::Internal,
                TaskErrorStage::Preparing,
                "无法读取下载队列",
            )
        })?;
        let mut running: Vec<_> = active
            .values()
            .filter(|task| task.started)
            .map(|task| task.snapshot.clone())
            .collect();
        running.sort_unstable_by(|a, b| {
            a.created_at_ms
                .cmp(&b.created_at_ms)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        let waiting = waiting_tasks(&active)
            .into_iter()
            .map(|task| task.snapshot.clone())
            .collect();
        Ok(DownloadQueue {
            running,
            waiting,
            max_concurrent_downloads: self.max_concurrent.load(Ordering::SeqCst),
        })
    }

    /// Reserve slots and change Queued -> Preparing under one lock, before spawn.
    fn claim_ready(&self) -> Vec<ReadyTask> {
        {
            let Ok(mut active) = self.active.lock() else {
                return Vec::new();
            };
            if self.dispatch_holds.load(Ordering::SeqCst) > 0 {
                return Vec::new();
            }
            let running = active.values().filter(|task| task.started).count();
            let capacity = self
                .max_concurrent
                .load(Ordering::SeqCst)
                .saturating_sub(running);
            let ids: Vec<_> = waiting_tasks(&active)
                .into_iter()
                .take(capacity)
                .map(|task| task.snapshot.id.0.clone())
                .collect();
            let mut ready = Vec::new();
            for id in ids {
                let task = active.get_mut(&id).unwrap();
                task.started = true;
                task.snapshot.status = TaskStatus::Preparing;
                task.snapshot.revision = task.snapshot.revision.saturating_add(1);
                task.snapshot.updated_at_ms = now_ms();
                ready.push((
                    task.snapshot.clone(),
                    task.cancel.clone(),
                    task.diagnostics.clone(),
                ));
            }
            ready
        }
    }

    fn dispatch(self: &Arc<Self>) {
        for (snapshot, token, diagnostics) in self.claim_ready() {
            (self.on_update)(snapshot.clone());
            let manager = Arc::clone(self);
            tauri::async_runtime::spawn(async move {
                manager
                    .run(snapshot.id, snapshot.spec, token, diagnostics)
                    .await;
            });
        }
    }

    pub fn prioritize(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, TaskError> {
        let snapshot = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法调整排队顺序",
                )
            })?;
            let order = waiting_tasks(&active)
                .first()
                .map_or(0, |task| task.queue_order.saturating_sub(1));
            let task = active.get_mut(id).ok_or_else(|| {
                error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "只有等待下载的任务可以优先下载",
                )
            })?;
            if task.started || task.snapshot.status != TaskStatus::Queued {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "任务已离开等待队列，无需插队",
                ));
            }
            let mut snapshot = task.snapshot.clone();
            snapshot.revision = snapshot.revision.saturating_add(1);
            snapshot.updated_at_ms = now_ms();
            self.store.save_task(&snapshot)?;
            task.snapshot = snapshot.clone();
            task.queue_order = order;
            snapshot
        };
        (self.on_update)(snapshot.clone());
        self.dispatch();
        Ok(snapshot)
    }

    pub fn pause_all(self: &Arc<Self>) -> Result<BatchResult, TaskError> {
        let _batch = self.bulk_lock.try_lock().map_err(|_| {
            error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "批量操作正在进行，请稍后重试",
            )
        })?;
        let _hold = self.hold_dispatch()?;
        let queue = self.queue()?;
        let ids: Vec<_> = queue
            .running
            .into_iter()
            .chain(queue.waiting)
            .filter(|task| {
                matches!(
                    task.status,
                    TaskStatus::Queued
                        | TaskStatus::Preparing
                        | TaskStatus::Downloading
                        | TaskStatus::Verifying
                )
            })
            .map(|task| task.id.0)
            .collect();
        let mut result = BatchResult::default();
        for id in ids {
            match self.pause(&id) {
                Ok(task) if matches!(task.status, TaskStatus::Pausing | TaskStatus::Paused) => {
                    result.changed += 1
                }
                Ok(_) => result.skipped += 1,
                Err(failure) => result.failure(&id, failure),
            }
        }
        Ok(result)
    }

    pub fn resume_all(self: &Arc<Self>) -> Result<BatchResult, TaskError> {
        let _batch = self.bulk_lock.try_lock().map_err(|_| {
            error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "批量操作正在进行，请稍后重试",
            )
        })?;
        let _hold = self.hold_dispatch()?;
        if self
            .queue()?
            .running
            .iter()
            .any(|task| task.status == TaskStatus::Pausing)
        {
            return Err(error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Preparing,
                "任务正在暂停，请等待暂停完成后再全部继续",
            ));
        }
        let (tasks, skipped) = self.store.resume_candidates(128)?;
        let mut result = BatchResult {
            skipped,
            ..BatchResult::default()
        };
        for task in tasks {
            match self.resume(task.id.as_str()) {
                Ok(_) => result.changed += 1,
                Err(failure) => result.failure(task.id.as_str(), failure),
            }
        }
        // Rebuild only waiting order. Active workers keep their ownership/slots.
        {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法恢复排队顺序",
                )
            })?;
            let mut ids: Vec<_> = waiting_tasks(&active)
                .iter()
                .map(|task| (task.snapshot.created_at_ms, task.snapshot.id.0.clone()))
                .collect();
            ids.sort_unstable();
            for (order, (_, id)) in ids.into_iter().enumerate() {
                active.get_mut(&id).unwrap().queue_order = order as i64;
            }
        }
        Ok(result)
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
            self.ensure_not_exporting(id)?;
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
            let discard_resume =
                resume::fingerprint(&updated.spec) != resume::fingerprint(&request.spec);
            if discard_resume {
                updated.resume = None;
                updated.progress = TaskProgress::default();
            }
            updated.spec = request.spec;
            updated.revision = updated.revision.saturating_add(1);
            updated.updated_at_ms = now_ms();
            if discard_resume {
                self.store.save_task_discarding_resume(&updated)?;
            } else {
                self.store.save_task(&updated)?;
            }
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
        if snapshot.status == TaskStatus::Paused {
            self.store.save_task(&snapshot)?;
            (self.on_update)(snapshot.clone());
            return Ok(snapshot);
        }
        self.start(snapshot, None, false)
    }

    fn start(
        self: &Arc<Self>,
        snapshot: TaskSnapshot,
        expected_revision: Option<u64>,
        keep_resume: bool,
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
            self.ensure_not_exporting(snapshot.id.as_str())?;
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
            self.store.start_task_with_resume_policy(
                &snapshot,
                &diagnostics.snapshot(),
                !keep_resume,
            )?;
            let queue_order = waiting_tasks(&active)
                .last()
                .map_or(0, |task| task.queue_order.saturating_add(1));
            active.insert(
                snapshot.id.0.clone(),
                ActiveTask {
                    snapshot: snapshot.clone(),
                    cancel: token.clone(),
                    pause_requested: false,
                    last_saved: Instant::now(),
                    diagnostics: Arc::clone(&diagnostics),
                    persistence_error: None,
                    started: false,
                    queue_order,
                },
            );
        }
        (self.on_update)(snapshot.clone());
        self.dispatch();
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

    pub fn cancel(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, TaskError> {
        let (snapshot, started, diagnostics, saved) = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法取消任务",
                )
            })?;
            self.ensure_not_exporting(id)?;
            let Some(task) = active.get_mut(id) else {
                let mut snapshot = self.store.load_task(&TaskId::new(id))?;
                if snapshot.status == TaskStatus::Paused {
                    if let Some(checkpoint) = self.store.load_resume(&snapshot.id)? {
                        self.store
                            .artifacts()
                            .discard_temporary(&snapshot.id, &checkpoint.part_path)?;
                    }
                    self.store.clear_resume(&snapshot.id)?;
                    snapshot.resume = None;
                    snapshot.status = TaskStatus::Cancelled;
                    snapshot.revision = snapshot.revision.saturating_add(1);
                    snapshot.updated_at_ms = now_ms();
                    self.store.save_task(&snapshot)?;
                    (self.on_update)(snapshot.clone());
                }
                return Ok(snapshot);
            };
            if is_terminal(task.snapshot.status) {
                return Ok(task.snapshot.clone());
            }
            task.cancel.cancel();
            task.pause_requested = false;
            task.snapshot.status = TaskStatus::Cancelling;
            task.snapshot.revision += 1;
            task.snapshot.updated_at_ms = now_ms();
            let snapshot = task.snapshot.clone();
            let saved = self.store.save_task(&snapshot);
            (snapshot, task.started, task.diagnostics.clone(), saved)
        };
        (self.on_update)(snapshot.clone());
        if !started {
            self.finish(&snapshot.id, &diagnostics, Err(DownloadFailure::Cancelled));
        }
        saved?;
        if !started {
            self.snapshot(id)
        } else {
            Ok(snapshot)
        }
    }

    pub fn pause(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, TaskError> {
        let (snapshot, started, diagnostics, saved) = {
            let mut active = self.active.lock().map_err(|_| {
                error(
                    TaskErrorCode::Internal,
                    TaskErrorStage::Preparing,
                    "无法暂停任务",
                )
            })?;
            self.ensure_not_exporting(id)?;
            let Some(task) = active.get_mut(id) else {
                return self.store.load_task(&TaskId::new(id));
            };
            if !matches!(task.snapshot.spec.protocol, ProtocolSpec::Http { .. }) {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "只有 HTTP 任务支持暂停",
                ));
            }
            if is_terminal(task.snapshot.status) || task.snapshot.status == TaskStatus::Pausing {
                return Ok(task.snapshot.clone());
            }
            if task.snapshot.status == TaskStatus::Cancelling {
                return Err(error(
                    TaskErrorCode::InvalidInput,
                    TaskErrorStage::Preparing,
                    "任务正在取消",
                ));
            }
            task.pause_requested = true;
            task.cancel.cancel();
            task.snapshot.status = TaskStatus::Pausing;
            task.snapshot.revision = task.snapshot.revision.saturating_add(1);
            task.snapshot.updated_at_ms = now_ms();
            let snapshot = task.snapshot.clone();
            let saved = self.store.save_task(&snapshot);
            (snapshot, task.started, task.diagnostics.clone(), saved)
        };
        (self.on_update)(snapshot.clone());
        if !started {
            self.finish(&snapshot.id, &diagnostics, Err(DownloadFailure::Cancelled));
        }
        saved?;
        if !started {
            self.snapshot(id)
        } else {
            Ok(snapshot)
        }
    }

    pub fn resume(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, TaskError> {
        let previous = self.snapshot(id)?;
        if !matches!(previous.spec.protocol, ProtocolSpec::Http { .. })
            || !matches!(previous.status, TaskStatus::Paused | TaskStatus::Failed)
        {
            return Err(error(
                TaskErrorCode::InvalidInput,
                TaskErrorStage::Restoring,
                "只能继续已暂停或失败的 HTTP 任务",
            ));
        }
        let checkpoint = self.store.load_resume(&previous.id)?;
        if let Some(cp) = &checkpoint {
            let info = cp.info(&previous.spec);
            if !info.can_resume {
                return Err(error(
                    TaskErrorCode::Integrity,
                    TaskErrorStage::Restoring,
                    info.reason.as_deref().unwrap_or("无法安全续传，请重新下载"),
                ));
            }
        } else if previous.progress.completed_bytes > 0 {
            return Err(error(
                TaskErrorCode::Integrity,
                TaskErrorStage::Restoring,
                "没有可靠断点，请重新下载",
            ));
        }
        let mut next = previous.clone();
        next.status = TaskStatus::Queued;
        next.spec.options.start_paused = false;
        next.last_error = None;
        next.progress.download_bytes_per_sec = 0;
        next.progress.eta_seconds = None;
        if let Some(cp) = checkpoint {
            next.progress.completed_bytes = cp.durable_bytes;
            next.progress.total_bytes = cp.total_bytes;
            next.resume = Some(cp.info(&next.spec));
        }
        next.revision = next.revision.saturating_add(1);
        next.updated_at_ms = now_ms();
        self.start(next, Some(previous.revision), true)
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
        self.start(snapshot, Some(previous.revision), false)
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
        self.ensure_not_exporting(id)?;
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
        if cancel.is_cancelled() {
            self.finish(&id, &diagnostics, Err(DownloadFailure::Cancelled));
            return;
        }
        // Resolve once after leaving the queue. Automatic retries keep the same
        // client and proxy; changing settings never reroutes an active transfer.
        let global_proxy = if matches!(spec.options.proxy, ProxyChoice::Inherit) {
            match self.store.proxy_settings() {
                Ok(settings) => settings,
                Err(failure) => {
                    self.finish(&id, &diagnostics, Err(DownloadFailure::Error(failure)));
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
            let work = resume::download(
                &spec,
                &id,
                &cancel,
                &sender,
                Arc::clone(&diagnostics),
                self.store.clone(),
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
        self.finish(&id, &diagnostics, outcome);
    }

    fn finish(
        self: &Arc<Self>,
        id: &TaskId,
        diagnostics: &Arc<DiagnosticRecorder>,
        outcome: Result<crate::http::DownloadOutcome, DownloadFailure>,
    ) {
        let Ok(mut active) = self.active.lock() else {
            return;
        };
        // Concurrent stop commands can finish a queued run synchronously. Its
        // late acknowledgement must never remove a newer run using the same ID.
        if !active.get(id.as_str()).is_some_and(|task| {
            !is_terminal(task.snapshot.status) && Arc::ptr_eq(&task.diagnostics, diagnostics)
        }) {
            return;
        }
        let Some(mut task) = active.remove(id.as_str()) else {
            return;
        };
        task.started = false;
        let measured = task.diagnostics.snapshot();
        task.snapshot.progress.completed_bytes = task
            .snapshot
            .progress
            .completed_bytes
            .max(measured.metrics.completed_bytes);
        match outcome {
            Ok(done) => {
                task.snapshot.status = TaskStatus::Completed;
                task.snapshot.spec.target.name = Some(done.file_name);
                task.snapshot.progress.completed_bytes = done.completed_bytes;
                task.snapshot.progress.total_bytes = done.total_bytes;
                task.snapshot.last_error = None;
            }
            Err(DownloadFailure::Cancelled) => {
                task.snapshot.status = if task.pause_requested {
                    TaskStatus::Paused
                } else {
                    TaskStatus::Cancelled
                };
                task.snapshot.last_error = None;
            }
            Err(DownloadFailure::Error(failure)) => {
                task.snapshot.status = TaskStatus::Failed;
                task.snapshot.last_error = Some(failure);
            }
        }
        match self.store.load_resume(id) {
            Ok(Some(checkpoint)) => {
                if matches!(
                    task.snapshot.status,
                    TaskStatus::Paused | TaskStatus::Failed
                ) {
                    task.snapshot.progress.completed_bytes = checkpoint.durable_bytes;
                    task.snapshot.progress.total_bytes = checkpoint.total_bytes;
                    let mut info = checkpoint.info(&task.snapshot.spec);
                    if let Some(failure) = &task.snapshot.last_error {
                        if failure.code == TaskErrorCode::Integrity
                            && failure.stage == TaskErrorStage::Restoring
                        {
                            info.can_resume = false;
                            info.reason = Some(failure.message.clone());
                        }
                    }
                    task.snapshot.resume = Some(info);
                }
            }
            Err(failure) => {
                task.snapshot.resume = None;
                if task.snapshot.last_error.is_none() {
                    task.snapshot.last_error = Some(failure);
                }
            }
            _ => {}
        }
        if task.snapshot.status == TaskStatus::Cancelled {
            if let Ok(Some(checkpoint)) = self.store.load_resume(id) {
                if let Err(failure) = self
                    .store
                    .artifacts()
                    .discard_temporary(id, &checkpoint.part_path)
                {
                    task.snapshot.last_error = Some(failure);
                }
            }
            if let Err(failure) = self.store.clear_resume(id) {
                task.snapshot.last_error = Some(failure);
            }
            task.snapshot.resume = None;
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
        if task.snapshot.status == TaskStatus::Completed {
            task.snapshot.resume = None;
        }
        let saved = self
            .store
            .save_task(&task.snapshot)
            .and_then(|()| self.store.save_diagnostics(&task.diagnostics.snapshot()));
        if saved.is_ok() && task.snapshot.status == TaskStatus::Completed {
            if let Err(error) = self.store.clear_resume(id) {
                eprintln!("Unable to remove completed checkpoint: {}", error.message);
            }
            task.snapshot.resume = None;
        }
        let snapshot = task.snapshot.clone();
        if let Err(failure) = saved {
            // Never replace the real download error or completed status with a
            // cache error. The bounded scheduling map retains unsaved terminals.
            task.persistence_error = Some(failure);
            active.insert(id.0.clone(), task);
        }
        drop(active);
        (self.on_update)(snapshot);
        self.dispatch();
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

fn waiting_tasks(active: &HashMap<String, ActiveTask>) -> Vec<&ActiveTask> {
    let mut tasks: Vec<_> = active
        .values()
        .filter(|task| {
            !task.started
                && task.snapshot.status == TaskStatus::Queued
                && !task.cancel.is_cancelled()
        })
        .collect();
    tasks.sort_unstable_by(|a, b| {
        a.queue_order
            .cmp(&b.queue_order)
            .then_with(|| a.snapshot.id.as_str().cmp(b.snapshot.id.as_str()))
    });
    tasks
}

fn is_terminal(status: TaskStatus) -> bool {
    matches!(
        status,
        TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Paused
    )
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod queue_tests;
