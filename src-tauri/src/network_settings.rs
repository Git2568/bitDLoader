//! 全局网络代理设置。任务可继承全局设置，或单独选择直连。

use serde::{Deserialize, Serialize};

use crate::core::{TaskError, TaskErrorCode, TaskErrorStage};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct GlobalProxySettings {
    pub mode: GlobalProxyMode,
    pub address: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GlobalProxyMode {
    #[default]
    System,
    Direct,
    Custom,
}

impl GlobalProxySettings {
    /// 仅校验启用的自定义地址，不将地址或认证信息写入错误消息。
    pub fn validate(mut self) -> Result<Self, TaskError> {
        self.address = self.address.trim().to_string();
        if self.mode != GlobalProxyMode::Custom {
            return Ok(self);
        }
        if self.address.is_empty() {
            return Err(invalid_proxy("请输入代理地址"));
        }
        let url =
            reqwest::Url::parse(&self.address).map_err(|_| invalid_proxy("代理地址格式无效"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid_proxy("代理仅支持 HTTP 或 HTTPS"));
        }
        if url.host_str().is_none() {
            return Err(invalid_proxy("代理地址缺少主机名"));
        }
        if url.port() == Some(0) {
            return Err(invalid_proxy("代理端口必须大于 0"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid_proxy("暂不支持带账号密码的代理"));
        }
        if url.query().is_some() || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
            return Err(invalid_proxy("代理地址不能包含路径、查询或片段"));
        }
        self.address = url.to_string();
        Ok(self)
    }
}

fn invalid_proxy(message: &str) -> TaskError {
    TaskError {
        code: TaskErrorCode::InvalidInput,
        stage: TaskErrorStage::Preparing,
        message: message.to_string(),
        detail: None,
        retryable: false,
    }
}
