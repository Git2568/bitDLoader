//! 每任务 JSON 历史和用户下载目录设置的本地存储。

use std::{
    cmp::Ordering,
    collections::BinaryHeap,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::artifacts::ArtifactStore;
use crate::core::{
    ProtocolStatus, SeedingStatus, TaskError, TaskErrorCode, TaskErrorStage, TaskId, TaskSnapshot,
    TaskStatus,
};
use crate::diagnostics::{
    DiagnosticEvent, DiagnosticFinding, DiagnosticStage, FindingCertainty, TaskDiagnostics,
};
use crate::http::resume::{store_error, Checkpoint};
use crate::network_settings::GlobalProxySettings;
use crate::queue_settings::QueueSettings;

/// 一页任务历史记录。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPage {
    pub items: Vec<TaskSnapshot>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

/// 任务历史存储。锁覆盖同一存储实例的读改写操作。
pub struct TaskStore {
    root: PathBuf,
    lock: Mutex<()>,
    artifacts: Arc<ArtifactStore>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    last_directory: Option<PathBuf>,
    proxy: GlobalProxySettings,
    queue: QueueSettings,
}

/// Undo data is durable before any multi-record update begins. Its presence
/// means the update did not commit, so a later access restores the old records.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecordTransaction {
    version: u32,
    task_id: TaskId,
    records: Vec<RecordBackup>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordKind {
    Task,
    Resume,
    Diagnostics,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecordBackup {
    kind: RecordKind,
    previous: Option<Vec<u8>>,
}

#[derive(Debug, Eq, PartialEq)]
struct Candidate {
    modified: u128,
    name: String,
    path: PathBuf,
}

// 堆顶是最差候选：最旧的修改时间，或同时间下名称更大的文件。
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        candidate_order(self, other)
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl TaskStore {
    /// 创建存储并建立 root/tasks 目录。
    pub fn new(root: PathBuf) -> Result<Self, TaskError> {
        fs::create_dir_all(root.join("tasks"))
            .map_err(|e| storage_error("创建任务存储目录失败", e))?;
        let store = Self {
            artifacts: Arc::new(ArtifactStore::new(root.join("files"))),
            root,
            lock: Mutex::new(()),
        };
        store.recover_transactions_locked()?;
        Ok(store)
    }

    pub fn artifacts(&self) -> &Arc<ArtifactStore> {
        &self.artifacts
    }

    pub(crate) fn load_resume(&self, id: &TaskId) -> Result<Option<Checkpoint>, TaskError> {
        validate_id(id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.load_resume_locked(id)
    }

    fn load_resume_locked(&self, id: &TaskId) -> Result<Option<Checkpoint>, TaskError> {
        let path = self.resume_path(id);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error("读取恢复断点失败", error)),
        };
        if file
            .metadata()
            .map_err(|e| storage_error("读取断点信息失败", e))?
            .len()
            > 64 * 1024
        {
            return Err(store_error("恢复断点过大，请重新下载"));
        }
        let checkpoint: Checkpoint =
            serde_json::from_reader(file).map_err(|_| store_error("恢复断点损坏，请重新下载"))?;
        if checkpoint.task_id != *id || checkpoint.version != 1 {
            return Err(store_error("恢复断点与任务不匹配，请重新下载"));
        }
        Ok(Some(checkpoint))
    }

    pub(crate) fn save_resume(&self, checkpoint: &Checkpoint) -> Result<(), TaskError> {
        validate_id(&checkpoint.task_id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        if !self.task_path(&checkpoint.task_id).is_file() {
            return Err(store_error("任务已删除，停止保存恢复断点"));
        }
        if let Some(previous) = self.load_resume_locked(&checkpoint.task_id)? {
            if previous.generation != checkpoint.generation {
                return Err(store_error("下载内容代次已变化，拒绝旧断点"));
            }
            if previous.sequence >= checkpoint.sequence {
                return Ok(());
            }
        }
        atomic_json(&self.resume_path(&checkpoint.task_id), checkpoint)
    }

    pub(crate) fn clear_resume(&self, id: &TaskId) -> Result<(), TaskError> {
        validate_id(id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.clear_resume_locked(id)
    }

    fn clear_resume_locked(&self, id: &TaskId) -> Result<(), TaskError> {
        match fs::remove_file(self.resume_path(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error("移除恢复断点失败", error)),
        }
    }

    fn resume_path(&self, id: &TaskId) -> PathBuf {
        self.root
            .join("resume")
            .join(format!("{}.json", id.as_str()))
    }

    /// 原子保存单个任务快照，拒绝较旧 revision 覆盖较新记录。
    pub fn save_task(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        validate_id(&task.id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.save_task_locked(task)
    }

    /// Option changes and deliberate restarts must never remove a usable
    /// checkpoint before their new task snapshot has committed successfully.
    pub(crate) fn save_task_discarding_resume(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        validate_id(&task.id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.ensure_replacement_revision_locked(task)?;
        self.record_transaction_locked(&task.id, &[RecordKind::Task, RecordKind::Resume], || {
            self.save_task_locked(task)?;
            self.clear_resume_locked(&task.id)
        })
    }

    /// 加载指定任务快照。
    pub fn load_task(&self, id: &TaskId) -> Result<TaskSnapshot, TaskError> {
        validate_id(id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        let path = self.task_path(id);
        self.read_task_record_locked(&path)?.ok_or_else(|| {
            storage_text(
                "任务记录损坏，已保留原文件",
                format!("请检查 {}", self.quarantine_dir().display()),
            )
        })
    }

    /// 诊断记录独立存储，列表分页不加载曲线和过程事件。
    pub fn start_task(
        &self,
        task: &TaskSnapshot,
        report: &TaskDiagnostics,
    ) -> Result<(), TaskError> {
        self.start_task_with_resume_policy(task, report, false)
    }

    pub(crate) fn start_task_with_resume_policy(
        &self,
        task: &TaskSnapshot,
        report: &TaskDiagnostics,
        discard_resume: bool,
    ) -> Result<(), TaskError> {
        validate_id(&task.id)?;
        validate_id(&report.task_id)?;
        if task.id != report.task_id {
            return Err(storage_text("任务与过程记录不匹配", "任务 ID 不一致"));
        }
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.ensure_replacement_revision_locked(task)?;
        let mut records = vec![RecordKind::Task, RecordKind::Diagnostics];
        if discard_resume {
            records.push(RecordKind::Resume);
        }
        self.record_transaction_locked(&task.id, &records, || {
            atomic_json(&self.diagnostics_path(&report.task_id), report)?;
            self.save_task_locked(task)?;
            if discard_resume {
                self.clear_resume_locked(&task.id)?;
            }
            Ok(())
        })
    }

    /// 较晚结束的旧检查点不会覆盖新一轮或终态记录。
    pub fn save_diagnostics(&self, report: &TaskDiagnostics) -> Result<(), TaskError> {
        validate_id(&report.task_id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        // A checkpoint that finishes after deletion must not recreate history.
        if !self.task_path(&report.task_id).exists() {
            return Ok(());
        }
        let path = self.diagnostics_path(&report.task_id);
        if let Some(current) = self.load_diagnostics_locked(&report.task_id)? {
            if current.started_at_ms > report.started_at_ms
                || (current.started_at_ms == report.started_at_ms
                    && current.revision > report.revision)
            {
                return Ok(());
            }
        }
        atomic_json(&path, report)
    }

    /// 旧任务没有诊断文件时返回 None，损坏的记录仍返回可见错误。
    pub fn load_diagnostics(&self, id: &TaskId) -> Result<Option<TaskDiagnostics>, TaskError> {
        validate_id(id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        self.load_diagnostics_locked(id)
    }

    fn load_diagnostics_locked(&self, id: &TaskId) -> Result<Option<TaskDiagnostics>, TaskError> {
        let path = self.diagnostics_path(id);
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(storage_error("读取下载过程记录失败", error)),
        };
        if file
            .metadata()
            .map_err(|e| storage_error("读取过程记录信息失败", e))?
            .len()
            > 2 * 1024 * 1024
        {
            return Err(storage_text(
                "下载过程记录过大",
                "单任务过程记录上限为 2 MiB",
            ));
        }
        let report: TaskDiagnostics = serde_json::from_reader(file)
            .map_err(|e| storage_text("下载过程 JSON 损坏", e.to_string()))?;
        if report.task_id != *id {
            return Err(storage_text("下载过程记录与任务不匹配", "任务 ID 不一致"));
        }
        Ok(Some(report))
    }

    /// 分页读取任务历史，只反序列化当前页，最新修改记录在前。
    pub fn list_tasks(&self, offset: usize, limit: usize) -> Result<TaskPage, TaskError> {
        if !(1..=100).contains(&limit) || offset > 10_000 {
            return Err(storage_text(
                "分页参数无效",
                "limit 必须为 1..=100，offset 必须为 0..=10000",
            ));
        }
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        loop {
            let directory = self.tasks_dir();
            let mut total = 0usize;
            let keep = offset.saturating_add(limit);
            let mut candidates = BinaryHeap::with_capacity(keep);
            let entries =
                fs::read_dir(&directory).map_err(|e| storage_error("扫描任务目录失败", e))?;
            for entry in entries {
                let entry = entry.map_err(|e| storage_error("读取任务目录项失败", e))?;
                let path = entry.path();
                if path.extension().and_then(|v| v.to_str()) != Some("json") {
                    continue;
                }
                total = total.saturating_add(1);
                let metadata = entry
                    .metadata()
                    .map_err(|e| storage_error("读取任务文件信息失败", e))?;
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos())
                    .unwrap_or(0);
                let name = path
                    .file_name()
                    .and_then(|v| v.to_str())
                    .unwrap_or_default()
                    .to_string();
                if keep > 0 {
                    candidates.push(Candidate {
                        modified,
                        name,
                        path,
                    });

                    if candidates.len() > keep {
                        candidates.pop();
                    }
                }
            }
            let mut candidates = candidates.into_vec();
            candidates.sort_by(candidate_order);
            let mut items = Vec::new();
            let mut quarantined = false;
            for candidate in candidates.into_iter().skip(offset).take(limit) {
                match self.read_task_record_locked(&candidate.path)? {
                    Some(task) => items.push(task),
                    None => quarantined = true,
                }
            }
            if quarantined {
                // Removed corrupt candidates must not leave a short page or shift
                // healthy tasks past the requested offset. Refill from disk.
                continue;
            }
            return Ok(TaskPage {
                items,
                total,
                offset,
                limit,
            });
        }
    }

    /// Remove all metadata after optional file cleanup. Restore removed records
    /// if a later removal fails, so the user can retry the same deletion.
    pub fn remove_task(&self, id: &TaskId) -> Result<(), TaskError> {
        validate_id(id)?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        let paths = [
            self.diagnostics_path(id),
            self.resume_path(id),
            self.artifacts.manifest_path(id)?,
            self.task_path(id),
        ];
        let mut backups = Vec::new();
        for path in &paths {
            match fs::read(path) {
                Ok(bytes) => backups.push((path.clone(), bytes)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(storage_error("读取任务信息失败", error)),
            }
        }
        let mut removed: Vec<usize> = Vec::new();
        for (index, (path, _)) in backups.iter().enumerate() {
            if let Err(cause) = fs::remove_file(path) {
                let mut failure = storage_error("删除任务信息失败，请重试", cause);
                for removed_index in removed {
                    let (removed_path, bytes) = &backups[removed_index];
                    if let Err(restore_error) = atomic_bytes(removed_path, bytes) {
                        let detail = failure.detail.get_or_insert_with(String::new);
                        detail.push_str(&format!("；{}", restore_error.message));
                    }
                }
                return Err(failure);
            }
            removed.push(index);
        }
        Ok(())
    }

    /// 保存默认下载目录偏好。
    pub fn set_download_directory(&self, directory: &Path) -> Result<(), TaskError> {
        if directory.as_os_str().is_empty() {
            return Err(storage_text("下载目录无效", "目录不能为空"));
        }
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        let mut settings = self.read_settings_locked()?;
        settings.last_directory = Some(directory.to_path_buf());
        atomic_json(&self.settings_path(), &settings)
    }

    /// 读取默认下载目录偏好。
    pub fn download_directory(&self) -> Result<Option<PathBuf>, TaskError> {
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        Ok(self.read_settings_locked()?.last_directory)
    }

    pub fn queue_settings(&self) -> Result<QueueSettings, TaskError> {
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.read_settings_locked()?.queue.validate()
    }

    pub fn set_queue_settings(&self, queue: QueueSettings) -> Result<QueueSettings, TaskError> {
        let queue = queue.validate()?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        let mut settings = self.read_settings_locked()?;
        settings.queue = queue.clone();
        atomic_json(&self.settings_path(), &settings)?;
        Ok(queue)
    }

    /// Scan every history page, retaining only the oldest bounded set of resumable tasks.
    pub fn resume_candidates(&self, limit: usize) -> Result<(Vec<TaskSnapshot>, usize), TaskError> {
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        let mut candidates: Vec<TaskSnapshot> = Vec::new();
        let mut skipped = 0;
        for entry in
            fs::read_dir(self.tasks_dir()).map_err(|e| storage_error("扫描任务目录失败", e))?
        {
            let path = entry
                .map_err(|e| storage_error("读取任务目录项失败", e))?
                .path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let Some(task) = self.read_task_record_locked(&path)? else {
                continue;
            };
            if !matches!(task.spec.protocol, crate::core::ProtocolSpec::Http { .. })
                || !matches!(task.status, TaskStatus::Paused | TaskStatus::Failed)
            {
                continue;
            }
            if !task
                .resume
                .as_ref()
                .map_or(task.progress.completed_bytes == 0, |info| info.can_resume)
            {
                skipped += 1;
                continue;
            }
            candidates.push(task);
            candidates.sort_unstable_by(|a, b| {
                a.created_at_ms
                    .cmp(&b.created_at_ms)
                    .then_with(|| a.id.as_str().cmp(b.id.as_str()))
            });
            if candidates.len() > limit {
                candidates.pop();
                skipped += 1;
            }
        }
        Ok((candidates, skipped))
    }

    /// 读取全局代理；旧版本设置或首次使用默认继承系统代理。
    pub fn proxy_settings(&self) -> Result<GlobalProxySettings, TaskError> {
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.read_settings_locked()?.proxy.validate()
    }

    /// 只修改代理配置，保留已保存的下载目录。
    pub fn set_proxy_settings(
        &self,
        settings: GlobalProxySettings,
    ) -> Result<GlobalProxySettings, TaskError> {
        let proxy = settings.validate()?;
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        let mut settings = self.read_settings_locked()?;
        settings.proxy = proxy.clone();
        atomic_json(&self.settings_path(), &settings)?;
        Ok(proxy)
    }

    /// 调用方持有存储锁，避免设置字段读改写互相覆盖。
    fn read_settings_locked(&self) -> Result<Settings, TaskError> {
        let bytes = match fs::read(self.settings_path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Settings::default());
            }
            Err(error) => return Err(storage_error("读取设置失败", error)),
        };
        serde_json::from_slice(&bytes).map_err(|e| storage_text("设置 JSON 损坏", e.to_string()))
    }

    /// 将上次运行中断的活动任务标记为暂停，不自动开始下载。
    pub fn recover_interrupted(&self) -> Result<(), TaskError> {
        let _guard = self.lock.lock().map_err(|_| poisoned())?;
        self.recover_transactions_locked()?;
        let entries =
            fs::read_dir(self.tasks_dir()).map_err(|e| storage_error("扫描任务目录失败", e))?;
        for entry in entries {
            let path = entry
                .map_err(|e| storage_error("读取任务目录项失败", e))?
                .path();
            if path.extension().and_then(|v| v.to_str()) != Some("json") {
                continue;
            }
            let Some(mut task) = self.read_task_record_locked(&path)? else {
                continue;
            };
            if !matches!(
                task.status,
                TaskStatus::Queued
                    | TaskStatus::Preparing
                    | TaskStatus::Downloading
                    | TaskStatus::Pausing
                    | TaskStatus::Verifying
                    | TaskStatus::Cancelling
            ) {
                continue;
            }
            task.status = TaskStatus::Paused;
            task.progress.download_bytes_per_sec = 0;
            task.progress.upload_bytes_per_sec = 0;
            task.progress.eta_seconds = None;
            task.protocol = match task.protocol {
                ProtocolStatus::Http { .. } => ProtocolStatus::Http {
                    active_connections: 0,
                    range_supported: None,
                },
                ProtocolStatus::Bt { .. } => ProtocolStatus::Bt {
                    metadata_ready: false,
                    connected_peers: 0,
                    seeding: SeedingStatus::Inactive,
                },
            };
            let checkpoint = self.load_resume_locked(&task.id);
            task.resume = checkpoint
                .as_ref()
                .ok()
                .and_then(|cp| cp.as_ref())
                .map(|cp| cp.info(&task.spec));
            if let Some(info) = &task.resume {
                task.progress.completed_bytes = info.durable_bytes;
            }
            task.last_error = Some(TaskError {
                code: TaskErrorCode::Internal,
                stage: TaskErrorStage::Restoring,
                message: match (&task.resume, &checkpoint) {
                    (Some(info), _) if info.can_resume => {
                        "上次运行中断，可以继续下载；继续前将核对文件和远端版本".to_string()
                    }
                    (Some(info), _) => info
                        .reason
                        .clone()
                        .unwrap_or_else(|| "无法安全续传，请重新下载".into()),
                    (_, Err(error)) => error.message.clone(),
                    _ if task.progress.completed_bytes == 0 => {
                        "上次运行中断，可以继续开始下载".to_string()
                    }
                    _ => "旧任务没有可靠断点，请重新下载".to_string(),
                },
                detail: None,
                retryable: false,
            });
            task.revision = task.revision.saturating_add(1);
            task.updated_at_ms = now_ms();
            self.save_task_locked(&task)?;
            match self.load_diagnostics_locked(&task.id) {
                Ok(Some(mut report)) if report.finished_at_ms.is_none() => {
                    mark_diagnostics_interrupted(&mut report);
                    if let Err(error) = atomic_json(&self.diagnostics_path(&task.id), &report) {
                        eprintln!("Unable to recover optional diagnostics: {}", error.message);
                    }
                }
                Err(error) => eprintln!(
                    "Unable to read optional diagnostics during recovery: {}",
                    error.message
                ),
                _ => {}
            }
        }
        Ok(())
    }

    fn quarantine_dir(&self) -> PathBuf {
        self.root.join("quarantine").join("tasks")
    }

    /// Malformed records are preserved outside the live task index. Filesystem
    /// failures still propagate; a failed read is not evidence of bad JSON.
    fn read_task_record_locked(&self, path: &Path) -> Result<Option<TaskSnapshot>, TaskError> {
        let bytes = fs::read(path).map_err(|e| storage_error("读取任务记录失败", e))?;
        let decoded = serde_json::from_slice::<TaskSnapshot>(&bytes);
        let reason = match decoded {
            Ok(task) => {
                if validate_id(&task.id).is_ok()
                    && path.file_stem().and_then(|value| value.to_str()) == Some(task.id.as_str())
                {
                    return Ok(Some(task));
                }
                "任务 ID 与文件名不一致或无效".to_string()
            }
            Err(error) => format!("任务 JSON 无法解析：{error}"),
        };
        let directory = self.quarantine_dir();
        fs::create_dir_all(&directory).map_err(|e| storage_error("创建任务隔离目录失败", e))?;
        let name = format!("{}-{}", now_ms(), uuid::Uuid::new_v4());
        let preserved = directory.join(format!("{name}.json"));
        let explanation = format!(
            "原任务文件：{}\n隔离时间（Unix 毫秒）：{}\n原因：{}\n原始任务文件完整保留在同名 JSON 中；相关下载文件、断点和诊断记录未删除。\n",
            path.display(), now_ms(), reason
        );
        atomic_bytes(
            &directory.join(format!("{name}.txt")),
            explanation.as_bytes(),
        )?;
        fs::rename(path, &preserved).map_err(|e| storage_error("隔离损坏任务记录失败", e))?;
        eprintln!(
            "Damaged task record preserved at {}: {}",
            preserved.display(),
            reason
        );
        Ok(None)
    }

    fn transaction_path(&self, id: &TaskId) -> PathBuf {
        self.root
            .join("transactions")
            .join(format!("{}.json", id.as_str()))
    }

    fn record_path(&self, id: &TaskId, kind: RecordKind) -> PathBuf {
        match kind {
            RecordKind::Task => self.task_path(id),
            RecordKind::Resume => self.resume_path(id),
            RecordKind::Diagnostics => self.diagnostics_path(id),
        }
    }

    fn ensure_replacement_revision_locked(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        let bytes = match fs::read(self.task_path(&task.id)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error("读取已有任务记录失败", error)),
        };
        let current: TaskSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| storage_text("已有任务 JSON 损坏", e.to_string()))?;
        if current.id != task.id || current.revision > task.revision {
            return Err(storage_text(
                "任务记录已变化，请刷新后重试",
                "拒绝覆盖较新的任务记录",
            ));
        }
        Ok(())
    }

    fn record_transaction_locked(
        &self,
        id: &TaskId,
        kinds: &[RecordKind],
        write: impl FnOnce() -> Result<(), TaskError>,
    ) -> Result<(), TaskError> {
        let mut records = Vec::with_capacity(kinds.len());
        for &kind in kinds {
            let path = self.record_path(id, kind);
            let previous = read_optional_bytes(&path, 2 * 1024 * 1024)?;
            records.push(RecordBackup { kind, previous });
        }
        let transaction = RecordTransaction {
            version: 1,
            task_id: id.clone(),
            records,
        };
        let path = self.transaction_path(id);
        // Byte arrays use compact JSON so the bounded backups remain below
        // the recovery reader's 32 MiB limit, even for a full diagnostics file.
        let bytes = serde_json::to_vec(&transaction)
            .map_err(|e| storage_text("序列化任务恢复日志失败", e.to_string()))?;
        atomic_bytes(&path, &bytes)?;
        let result = write().and_then(|()| {
            fs::remove_file(&path).map_err(|e| storage_error("提交任务信息变更失败", e))
        });
        if let Err(mut failure) = result {
            if let Err(restore_error) = self.restore_transaction_locked(&transaction) {
                let detail = failure.detail.get_or_insert_with(String::new);
                detail.push_str(&format!(
                    "；恢复旧记录未完成：{}。恢复日志保留于 {}，后续访问会重试恢复",
                    restore_error.message,
                    path.display()
                ));
            }
            return Err(failure);
        }
        Ok(())
    }

    fn restore_transaction_locked(&self, transaction: &RecordTransaction) -> Result<(), TaskError> {
        for record in transaction.records.iter().rev() {
            let path = self.record_path(&transaction.task_id, record.kind);
            match &record.previous {
                Some(bytes) => atomic_bytes(&path, bytes)?,
                None => match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(storage_error("恢复旧任务信息失败", error)),
                },
            }
        }
        fs::remove_file(self.transaction_path(&transaction.task_id))
            .map_err(|e| storage_error("清理任务恢复日志失败", e))
    }

    fn recover_transactions_locked(&self) -> Result<(), TaskError> {
        let directory = self.root.join("transactions");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(storage_error("读取任务恢复目录失败", error)),
        };
        for entry in entries {
            let path = entry
                .map_err(|e| storage_error("读取任务恢复目录项失败", e))?
                .path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let bytes = read_optional_bytes(&path, 32 * 1024 * 1024)?
                .ok_or_else(|| storage_text("任务恢复日志丢失", path.display().to_string()))?;
            let transaction: RecordTransaction = serde_json::from_slice(&bytes).map_err(|e| {
                storage_text("任务恢复日志损坏，请保留文件并检查存储目录", e.to_string())
            })?;
            validate_id(&transaction.task_id)?;
            let mut kinds = Vec::new();
            for record in &transaction.records {
                if kinds.contains(&record.kind) {
                    return Err(storage_text("任务恢复日志无效", "存在重复记录"));
                }
                kinds.push(record.kind);
            }
            if transaction.version != 1
                || path != self.transaction_path(&transaction.task_id)
                || !kinds.contains(&RecordKind::Task)
                || kinds.len() > 3
            {
                return Err(storage_text(
                    "任务恢复日志无效",
                    "版本、任务 ID 或记录类型不匹配",
                ));
            }
            self.restore_transaction_locked(&transaction)?;
        }
        Ok(())
    }

    fn tasks_dir(&self) -> PathBuf {
        self.root.join("tasks")
    }

    fn task_path(&self, id: &TaskId) -> PathBuf {
        self.tasks_dir().join(format!("{}.json", id.as_str()))
    }

    fn settings_path(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    fn diagnostics_path(&self, id: &TaskId) -> PathBuf {
        self.root
            .join("diagnostics")
            .join(format!("{}.json", id.as_str()))
    }

    fn save_task_locked(&self, task: &TaskSnapshot) -> Result<(), TaskError> {
        let path = self.task_path(&task.id);
        if path.exists() {
            let current: TaskSnapshot = serde_json::from_slice(
                &fs::read(&path).map_err(|e| storage_error("读取已有任务记录失败", e))?,
            )
            .map_err(|e| storage_text("已有任务 JSON 损坏", e.to_string()))?;
            if task.revision < current.revision {
                return Ok(());
            }
        }
        atomic_json(&path, task)
    }
}

fn candidate_order(left: &Candidate, right: &Candidate) -> Ordering {
    right
        .modified
        .cmp(&left.modified)
        .then_with(|| left.name.cmp(&right.name))
}

/// Downtime is not network waiting time; incomplete recording stays explicit.
pub(crate) fn mark_diagnostics_interrupted(report: &mut TaskDiagnostics) {
    report.stage = DiagnosticStage::Interrupted;
    report.stage_started_at_ms = report.updated_at_ms;
    report.finished_at_ms = Some(report.updated_at_ms);
    report.active_connections = 0;
    report.metrics.current_bytes_per_sec = 0;
    report.revision = report.revision.saturating_add(1);
    if report.events.len() >= 100 {
        report.events.remove(0);
    }
    report.events.push(DiagnosticEvent {
        at_ms: report.updated_at_ms,
        stage: DiagnosticStage::Interrupted,
        attempt: report.attempt,
        message: "过程记录在上次保存处结束，之后的耗时和速度未知".into(),
        request: None,
    });
    report.findings.push(DiagnosticFinding {
        certainty: FindingCertainty::Unknown,
        code: "recording_interrupted".into(),
        title: "过程记录不完整".into(),
        evidence: "应用中断或最终过程记录未能保存，只保留最后一次本地记录".into(),
        suggestion: "结合任务最终状态和错误信息查看；未记录的时间不计入网络等待".into(),
    });
}

fn validate_id(id: &TaskId) -> Result<(), TaskError> {
    let value = id.as_str();
    if !(1..=128).contains(&value.len())
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(storage_text(
            "任务 ID 无效",
            "只允许 1..=128 个 ASCII 字母、数字、下划线或连字符",
        ));
    }
    Ok(())
}

fn read_optional_bytes(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, TaskError> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(storage_error("备份任务信息失败", error)),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| storage_error("读取任务信息备份失败", e))?;
    if bytes.len() as u64 > limit {
        return Err(storage_text(
            "任务信息过大，未修改原记录",
            "无法安全备份本轮任务信息",
        ));
    }
    Ok(Some(bytes))
}

fn atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), TaskError> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| storage_text("序列化任务失败", e.to_string()))?;
    atomic_bytes(path, &bytes)
}

fn atomic_bytes(path: &Path, bytes: &[u8]) -> Result<(), TaskError> {
    let parent = path
        .parent()
        .ok_or_else(|| storage_text("存储路径无效", "缺少父目录"))?;
    fs::create_dir_all(parent).map_err(|e| storage_error("创建存储目录失败", e))?;
    let mut temporary =
        NamedTempFile::new_in(parent).map_err(|e| storage_error("创建临时文件失败", e))?;
    temporary
        .write_all(bytes)
        .map_err(|e| storage_error("写入临时文件失败", e))?;
    temporary
        .flush()
        .map_err(|e| storage_error("刷新临时文件失败", e))?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|e| storage_error("同步临时文件失败", e))?;
    temporary
        .persist(path)
        .map(|_| ())
        .map_err(|e| storage_error("替换任务文件失败", e.error))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn poisoned() -> TaskError {
    storage_text("存储锁异常", "任务存储锁已中毒")
}

fn storage_error(message: &str, error: io::Error) -> TaskError {
    storage_text(message, error.to_string())
}

fn storage_text(message: &str, detail: impl Into<String>) -> TaskError {
    TaskError {
        code: TaskErrorCode::Storage,
        stage: TaskErrorStage::Restoring,
        message: message.to_string(),
        detail: Some(detail.into()),
        retryable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, status: TaskStatus, revision: u64) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(
            TaskId::new(id),
            crate::core::TaskSpec {
                target: crate::core::SaveTarget {
                    directory: PathBuf::from("C:\\Downloads"),
                    name: Some(format!("{id}.bin")),
                },
                options: crate::core::TaskOptions::default(),
                protocol: crate::core::ProtocolSpec::Http {
                    url: "https://example.com/file.bin".into(),
                    options: crate::core::HttpOptions::default(),
                },
                checksum: None,
            },
        );
        task.status = status;
        task.revision = revision;
        task
    }
    use std::fs::File;

    #[test]
    fn validates_task_ids() {
        assert!(validate_id(&TaskId::new("ok-1")).is_ok());
        assert!(validate_id(&TaskId::new("../bad")).is_err());
    }

    #[test]
    fn atomic_json_writes_and_reads() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("value.json");
        atomic_json(&path, &serde_json::json!({"ok": true})).unwrap();
        assert!(path.exists());
        let _: serde_json::Value = serde_json::from_reader(File::open(path).unwrap()).unwrap();
    }

    #[test]
    fn persists_page_and_ignores_lower_revision() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        for id in ["one", "two", "three"] {
            store.save_task(&sample(id, TaskStatus::Queued, 2)).unwrap();
        }
        let page = store.list_tasks(1, 1).unwrap();
        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 1);

        store
            .save_task(&sample("one", TaskStatus::Failed, 1))
            .unwrap();
        assert_eq!(store.load_task(&TaskId::new("one")).unwrap().revision, 2);
    }

    #[test]
    fn recovers_interrupted_task_as_paused() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let mut task = sample("active", TaskStatus::Downloading, 4);
        task.progress.download_bytes_per_sec = 123;
        task.progress.upload_bytes_per_sec = 45;
        task.progress.eta_seconds = Some(99);
        store.save_task(&task).unwrap();

        store.recover_interrupted().unwrap();
        let recovered = store.load_task(&TaskId::new("active")).unwrap();
        assert_eq!(recovered.status, TaskStatus::Paused);
        assert_eq!(recovered.progress.download_bytes_per_sec, 0);
        assert_eq!(recovered.progress.upload_bytes_per_sec, 0);
        assert_eq!(recovered.progress.eta_seconds, None);
        assert_eq!(recovered.revision, 5);
        assert_eq!(
            recovered.protocol,
            ProtocolStatus::Http {
                active_connections: 0,
                range_supported: None
            }
        );
        assert_eq!(
            recovered.last_error.unwrap().stage,
            TaskErrorStage::Restoring
        );
    }

    #[test]
    fn corrupt_history_is_preserved_without_blocking_healthy_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let healthy = sample("healthy", TaskStatus::Downloading, 4);
        store.save_task(&healthy).unwrap();
        let bad = TaskId::new("damaged");
        let original = b"{ interrupted JSON";
        fs::write(store.task_path(&bad), original).unwrap();
        atomic_bytes(&store.resume_path(&bad), b"preserved checkpoint").unwrap();
        atomic_bytes(&store.diagnostics_path(&bad), b"preserved diagnostics").unwrap();

        store.recover_interrupted().unwrap();

        assert_eq!(
            store.load_task(&healthy.id).unwrap().status,
            TaskStatus::Paused
        );
        let page = store.list_tasks(0, 20).unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, healthy.id);
        assert!(!store.task_path(&bad).exists());
        assert_eq!(
            fs::read(store.resume_path(&bad)).unwrap(),
            b"preserved checkpoint"
        );
        assert_eq!(
            fs::read(store.diagnostics_path(&bad)).unwrap(),
            b"preserved diagnostics"
        );
        let entries: Vec<_> = fs::read_dir(store.quarantine_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 2);
        let preserved = entries
            .iter()
            .find(|path| path.extension().unwrap() == "json")
            .unwrap();
        assert_eq!(fs::read(preserved).unwrap(), original);
        let explanation = entries
            .iter()
            .find(|path| path.extension().unwrap() == "txt")
            .unwrap();
        assert!(fs::read_to_string(explanation)
            .unwrap()
            .contains("damaged.json"));
    }

    #[test]
    fn list_refills_after_quarantining_invalid_candidates() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        for id in ["one", "two", "three"] {
            store.save_task(&sample(id, TaskStatus::Paused, 1)).unwrap();
        }
        fs::write(store.task_path(&TaskId::new("bad-json")), b"invalid").unwrap();
        // Valid JSON with a different task ID must not shadow a healthy record.
        atomic_json(
            &store.task_path(&TaskId::new("wrong-id")),
            &sample("one", TaskStatus::Paused, 50),
        )
        .unwrap();

        let page = store.list_tasks(0, 20).unwrap();

        assert_eq!(page.total, 3);
        assert_eq!(page.items.len(), 3);
        assert_eq!(store.load_task(&TaskId::new("one")).unwrap().revision, 1);
        assert_eq!(fs::read_dir(store.quarantine_dir()).unwrap().count(), 4);
    }

    #[test]
    fn resume_scan_isolates_corrupt_records_but_io_failures_remain_errors() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        store
            .save_task(&sample("healthy", TaskStatus::Paused, 1))
            .unwrap();
        fs::write(store.task_path(&TaskId::new("bad")), b"invalid").unwrap();
        let (candidates, skipped) = store.resume_candidates(10).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(skipped, 0);
        let unreadable = store.task_path(&TaskId::new("not-a-file"));
        fs::create_dir(&unreadable).unwrap();
        assert!(store.recover_interrupted().is_err());
        assert!(store.list_tasks(0, 20).is_err());
        assert!(unreadable.is_dir());
    }

    fn transaction_fixture(store: &TaskStore) -> (TaskSnapshot, TaskSnapshot) {
        let previous = sample("transaction", TaskStatus::Paused, 3);
        store.save_task(&previous).unwrap();
        atomic_bytes(
            &store.resume_path(&previous.id),
            b"previous checkpoint bytes",
        )
        .unwrap();
        atomic_bytes(
            &store.diagnostics_path(&previous.id),
            b"previous diagnostic bytes",
        )
        .unwrap();
        let mut next = previous.clone();
        next.revision += 1;
        next.spec.target.name = Some("new-name.bin".into());
        (previous, next)
    }

    #[test]
    fn failed_record_transaction_restores_task_checkpoint_and_diagnostics() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let (previous, next) = transaction_fixture(&store);

        let result = store.record_transaction_locked(
            &previous.id,
            &[
                RecordKind::Task,
                RecordKind::Resume,
                RecordKind::Diagnostics,
            ],
            || {
                store.save_task_locked(&next)?;
                store.clear_resume_locked(&previous.id)?;
                atomic_bytes(&store.diagnostics_path(&previous.id), b"new round")?;
                Err(storage_text("模拟提交失败", "regression fixture"))
            },
        );

        assert!(result.is_err());
        assert_eq!(store.load_task(&previous.id).unwrap(), previous);
        assert_eq!(
            fs::read(store.resume_path(&previous.id)).unwrap(),
            b"previous checkpoint bytes"
        );
        assert_eq!(
            fs::read(store.diagnostics_path(&previous.id)).unwrap(),
            b"previous diagnostic bytes"
        );
        assert!(!store.transaction_path(&previous.id).exists());
    }

    #[test]
    fn interrupted_record_transaction_is_undone_before_history_is_loaded() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let (previous, next) = transaction_fixture(&store);
        let transaction = RecordTransaction {
            version: 1,
            task_id: previous.id.clone(),
            records: [
                RecordKind::Task,
                RecordKind::Resume,
                RecordKind::Diagnostics,
            ]
            .into_iter()
            .map(|kind| RecordBackup {
                kind,
                previous: Some(fs::read(store.record_path(&previous.id, kind)).unwrap()),
            })
            .collect(),
        };
        atomic_json(&store.transaction_path(&previous.id), &transaction).unwrap();
        store.save_task_locked(&next).unwrap();
        store.clear_resume_locked(&previous.id).unwrap();
        atomic_bytes(&store.diagnostics_path(&previous.id), b"uncommitted round").unwrap();
        drop(store);

        let reopened = TaskStore::new(directory.path().to_path_buf()).unwrap();

        assert_eq!(reopened.load_task(&previous.id).unwrap(), previous);
        assert_eq!(
            fs::read(reopened.resume_path(&previous.id)).unwrap(),
            b"previous checkpoint bytes"
        );
        assert_eq!(
            fs::read(reopened.diagnostics_path(&previous.id)).unwrap(),
            b"previous diagnostic bytes"
        );
        assert!(!reopened.transaction_path(&previous.id).exists());
    }

    #[test]
    fn incomplete_rollback_retains_undo_data_until_recovery_can_finish() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let (previous, next) = transaction_fixture(&store);
        let checkpoint_path = store.resume_path(&previous.id);
        let result = store.record_transaction_locked(
            &previous.id,
            &[RecordKind::Task, RecordKind::Resume],
            || {
                store.save_task_locked(&next)?;
                store.clear_resume_locked(&previous.id)?;
                fs::create_dir(&checkpoint_path).unwrap();
                Err(storage_text("模拟写入和恢复失败", "regression fixture"))
            },
        );
        assert!(result.is_err());
        assert!(store.transaction_path(&previous.id).is_file());
        // Readers cannot observe the partly committed task while undo is blocked.
        assert!(store.load_task(&previous.id).is_err());
        fs::remove_dir(&checkpoint_path).unwrap();

        assert_eq!(store.load_task(&previous.id).unwrap(), previous);
        assert_eq!(
            fs::read(checkpoint_path).unwrap(),
            b"previous checkpoint bytes"
        );
        assert!(!store.transaction_path(&previous.id).exists());
    }

    #[test]
    fn successful_reset_commits_new_task_and_stale_reset_preserves_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let store = TaskStore::new(directory.path().to_path_buf()).unwrap();
        let (previous, next) = transaction_fixture(&store);
        let mut stale = next.clone();
        stale.revision = previous.revision - 1;
        assert!(store.save_task_discarding_resume(&stale).is_err());
        assert_eq!(
            fs::read(store.resume_path(&previous.id)).unwrap(),
            b"previous checkpoint bytes"
        );

        store.save_task_discarding_resume(&next).unwrap();

        assert_eq!(store.load_task(&previous.id).unwrap(), next);
        assert!(!store.resume_path(&previous.id).exists());
        assert!(!store.transaction_path(&previous.id).exists());
    }
}
