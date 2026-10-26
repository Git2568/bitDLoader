//! 供未来调度器、存储层和界面共享的可序列化任务模型。
//!
//! 这些类型不包含运行时句柄或恢复结构；本轮也不校验 URL、路径或状态转换。

use std::{
    num::{NonZeroU16, NonZeroU64},
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

/// 标识一个本地任务实例。
///
/// 未来由后台创建流程负责生成唯一值。任务 ID 有意与内容 Hash 分离。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub String);

impl TaskId {
    /// 从已有值创建任务 ID。
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 返回 ID 的字符串值。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// 创建任务的请求，不接受调用方提供的 ID 或运行时状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateTaskRequest {
    pub spec: TaskSpec,
}

/// 调度前由用户定义的任务描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskSpec {
    pub target: SaveTarget,
    #[serde(default)]
    pub options: TaskOptions,
    pub protocol: ProtocolSpec,
    /// 用户可选的整文件校验要求；未填写时不进行哈希比对。
    #[serde(default)]
    pub checksum: Option<ChecksumSpec>,
}

/// 整文件完整性校验算法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecksumAlgorithm {
    Md5,
    Sha256,
}

/// 十六进制的预期校验值，创建时校验长度并规范为小写。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChecksumSpec {
    pub algorithm: ChecksumAlgorithm,
    pub expected: String,
}

/// 输出目录和可选输出名称。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SaveTarget {
    /// 输出目录。
    pub directory: PathBuf,
    /// 可选的输出文件名或 BT 根名称；合法性由后续输入解析或引擎校验。
    #[serde(default)]
    pub name: Option<String>,
}

/// 用户可配置的任务选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskOptions {
    pub priority: TaskPriority,
    pub start_paused: bool,
    pub download_limit: RateLimit,
    pub proxy: ProxyChoice,
    pub file_conflict: FileConflictPolicy,
}

/// 调度优先级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskPriority {
    Low,
    #[default]
    Normal,
    High,
}

/// 任务级下载或上传限速。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum RateLimit {
    #[default]
    Inherit,
    /// 只取消任务级限制，全局限制仍可能生效。
    Unlimited,
    BytesPerSecond(NonZeroU64),
}

/// 任务的代理选择。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum ProxyChoice {
    #[default]
    Inherit,
    Direct,
    /// A task-owned HTTP(S) proxy endpoint, independent of global settings.
    Custom(String),
    /// 引用单独保存的代理配置 ID。
    Profile(String),
}

/// 目标文件已存在时采用的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FileConflictPolicy {
    #[default]
    Rename,
    Fail,
}

/// 协议专属的任务来源和选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProtocolSpec {
    Http {
        url: String,
        #[serde(default)]
        options: HttpOptions,
    },
    Bt {
        source: BtSource,
        #[serde(default)]
        options: BtOptions,
    },
}

/// HTTP 请求选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct HttpOptions {
    /// `None` 自动选择连接策略；当前执行器支持上限 1、2、4。
    pub max_connections: Option<NonZeroU16>,
    pub headers: Vec<HttpHeader>,
    /// `None` 继承全局配置，零表示不重试。
    pub max_retries: Option<u32>,
}

/// 一个 HTTP 请求头。使用数组可以保留重复请求头的表达能力。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

/// BT 初始来源。元数据和恢复信息将在后续单独持久化。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum BtSource {
    Magnet { uri: String },
    TorrentFile { path: PathBuf },
}

/// BT 专属任务选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct BtOptions {
    /// 文件索引从 0 开始；`None` 表示全选；空数组待创建校验拒绝。
    pub selected_files: Option<Vec<u32>>,
    pub sequential: bool,
    pub upload_limit: RateLimit,
    pub seed_policy: SeedPolicy,
}

/// 下载完成后继续 BT 上传的策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SeedPolicy {
    #[default]
    Inherit,
    StopAfterDownload,
    UntilStopped,
}

/// 下载生命周期状态，不表示 BT 上传已经停止。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Preparing,
    Downloading,
    Pausing,
    Paused,
    Verifying,
    Completed,
    Cancelling,
    Cancelled,
    Failed,
}

/// 用于展示的进度，与持久化恢复检查点分离。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TaskProgress {
    /// 已知时为总字节数。
    pub total_bytes: Option<u64>,
    /// 去重后有效写入的字节数；BT 只统计已校验分片，不等于恢复检查点。
    pub completed_bytes: u64,
    pub download_bytes_per_sec: u64,
    pub upload_bytes_per_sec: u64,
    pub eta_seconds: Option<u64>,
}

/// 协议专属的运行时状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ProtocolStatus {
    Http {
        active_connections: u16,
        range_supported: Option<bool>,
    },
    Bt {
        metadata_ready: bool,
        connected_peers: u32,
        seeding: SeedingStatus,
    },
}

/// 当前 BT 上传状态，独立于下载生命周期。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SeedingStatus {
    #[default]
    Inactive,
    Seeding,
    Paused,
}

/// 结构化任务错误。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskError {
    pub code: TaskErrorCode,
    pub stage: TaskErrorStage,
    pub message: String,
    #[serde(default)]
    pub detail: Option<String>,
    pub retryable: bool,
}

/// 稳定的任务错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskErrorCode {
    InvalidInput,
    Network,
    Timeout,
    Protocol,
    /// HTTP 403 access refusal, distinct from content or checkpoint corruption.
    HttpForbidden,
    Storage,
    Integrity,
    Internal,
}

/// 错误发生的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskErrorStage {
    Preparing,
    Connecting,
    Downloading,
    Writing,
    Verifying,
    Restoring,
    Seeding,
}

/// Lightweight recovery capability; the durable file checkpoint is stored separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeInfo {
    pub durable_bytes: u64,
    /// Only the verified continuous prefix can be exported without holes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exportable_bytes: Option<u64>,
    pub can_resume: bool,
    pub reason: Option<String>,
}

/// 可序列化的任务快照。运行时句柄和恢复结构位于其他模型中。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSnapshot {
    pub id: TaskId,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    pub progress: TaskProgress,
    pub protocol: ProtocolStatus,
    pub last_error: Option<TaskError>,
    #[serde(default)]
    pub resume: Option<ResumeInfo>,
    pub revision: u64,
    #[serde(default)]
    pub created_at_ms: u64,
    #[serde(default)]
    pub updated_at_ms: u64,
}

impl TaskSnapshot {
    /// 根据任务描述初始化快照，不执行调度或文件访问。
    pub fn new(id: TaskId, spec: TaskSpec) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let status = if spec.options.start_paused {
            TaskStatus::Paused
        } else {
            TaskStatus::Queued
        };
        let protocol = match &spec.protocol {
            ProtocolSpec::Http { .. } => ProtocolStatus::Http {
                active_connections: 0,
                range_supported: None,
            },
            ProtocolSpec::Bt { .. } => ProtocolStatus::Bt {
                metadata_ready: false,
                connected_peers: 0,
                seeding: SeedingStatus::Inactive,
            },
        };
        Self {
            id,
            spec,
            status,
            progress: TaskProgress::default(),
            protocol,
            last_error: None,
            resume: None,
            revision: 0,
            created_at_ms: now,
            updated_at_ms: now,
        }
    }
}
