use serde::{Deserialize, Serialize};

use crate::core::{TaskError, TaskErrorCode, TaskErrorStage};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct QueueSettings {
    pub max_concurrent_downloads: usize,
}

impl Default for QueueSettings {
    fn default() -> Self {
        Self {
            max_concurrent_downloads: 3,
        }
    }
}

impl QueueSettings {
    pub fn validate(self) -> Result<Self, TaskError> {
        if !(1..=10).contains(&self.max_concurrent_downloads) {
            return Err(TaskError {
                code: TaskErrorCode::InvalidInput,
                stage: TaskErrorStage::Preparing,
                message: "同时下载任务数必须为 1–10 的整数".into(),
                detail: None,
                retryable: false,
            });
        }
        Ok(self)
    }
}
