//! 全局与任务级代理。显式任务代理不依赖全局或系统代理设置。

use serde::{Deserialize, Serialize};

use crate::core::{ProxyChoice, TaskError, TaskErrorCode, TaskErrorStage};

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
        self.address = normalize_proxy_address(&self.address)?;
        Ok(self)
    }
}

/// Accept IP:port without requiring a scheme. Existing HTTP(S) URLs remain valid.
/// Never echo user-provided endpoint text in errors.
pub(crate) fn normalize_proxy_address(address: &str) -> Result<String, TaskError> {
    let address = address.trim();
    if address.is_empty() {
        return Err(invalid_proxy("请输入代理 IP 和端口，例如 127.0.0.1:7890"));
    }
    if address.chars().any(char::is_whitespace) || address.chars().any(char::is_control) {
        return Err(invalid_proxy("代理地址不能包含空白或控制字符"));
    }
    let has_scheme = address.contains("://");
    if !has_scheme
        && !address.rsplit_once(':').is_some_and(|(_, port)| {
            !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return Err(invalid_proxy("请填写代理 IP:端口；IPv6 使用 [地址]:端口"));
    }
    let input = if has_scheme {
        address.to_string()
    } else {
        format!("http://{address}")
    };
    let url = reqwest::Url::parse(&input).map_err(|_| invalid_proxy("代理 IP 或端口格式无效"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid_proxy("代理仅支持 HTTP 或 HTTPS"));
    }
    if url.host_str().is_none() {
        return Err(invalid_proxy("代理地址缺少 IP 或主机名"));
    }
    if url.port() == Some(0) {
        return Err(invalid_proxy("代理端口必须为 1 到 65535"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid_proxy("暂不支持带账号密码的代理"));
    }
    if url.query().is_some() || url.fragment().is_some() || !matches!(url.path(), "" | "/") {
        return Err(invalid_proxy("代理地址不能包含路径、查询或片段"));
    }
    Ok(url.to_string())
}

/// Only inheritance consults global settings. A task's manual endpoint wins even
/// if the saved global custom endpoint is invalid or unavailable.
pub(crate) fn resolve_task_proxy(
    choice: &ProxyChoice,
    global: &GlobalProxySettings,
) -> Result<GlobalProxySettings, TaskError> {
    match choice {
        ProxyChoice::Inherit => global.clone().validate(),
        ProxyChoice::Custom(address) => GlobalProxySettings {
            mode: GlobalProxyMode::Custom,
            address: address.clone(),
        }
        .validate(),
        ProxyChoice::Direct => Ok(GlobalProxySettings {
            mode: GlobalProxyMode::Direct,
            address: String::new(),
        }),
        ProxyChoice::Profile(_) => Err(invalid_proxy(
            "当前版本不支持代理配置 Profile，请改用手动代理",
        )),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ip_port_and_preserves_existing_proxy_urls() {
        for (input, expected) in [
            (" 127.0.0.1:7890 ", "http://127.0.0.1:7890/"),
            ("[::1]:8080", "http://[::1]:8080/"),
            ("proxy.example:3128", "http://proxy.example:3128/"),
            ("https://proxy.example:8443", "https://proxy.example:8443/"),
        ] {
            assert_eq!(normalize_proxy_address(input).unwrap(), expected);
        }
        for input in [
            "",
            "127.0.0.1",
            "127.0.0.1:0",
            "127.0.0.1:65536",
            "127.0.0.1:abc",
            "socks5://127.0.0.1:1080",
            "http://user:secret@proxy.example:8080",
            "http://proxy.example:8080/path",
            "http://proxy.example:8080/?token=secret",
            "http://proxy.example:8080/#fragment",
            "127.0.0.1:78\n90",
        ] {
            let error = normalize_proxy_address(input).unwrap_err();
            assert!(!error.message.contains("secret"));
            assert!(error.detail.is_none());
        }
    }

    #[test]
    fn task_override_is_independent_of_invalid_global_proxy() {
        let invalid_global = GlobalProxySettings {
            mode: GlobalProxyMode::Custom,
            address: "not a proxy".into(),
        };
        let resolved = resolve_task_proxy(
            &ProxyChoice::Custom("127.0.0.1:7891".into()),
            &invalid_global,
        )
        .unwrap();
        assert_eq!(resolved.mode, GlobalProxyMode::Custom);
        assert_eq!(resolved.address, "http://127.0.0.1:7891/");
        assert!(resolve_task_proxy(&ProxyChoice::Inherit, &invalid_global).is_err());
        assert_eq!(
            resolve_task_proxy(&ProxyChoice::Direct, &invalid_global)
                .unwrap()
                .mode,
            GlobalProxyMode::Direct
        );
        for mode in [
            GlobalProxyMode::Direct,
            GlobalProxyMode::System,
            GlobalProxyMode::Custom,
        ] {
            let global = GlobalProxySettings {
                mode,
                address: "127.0.0.1:7890".into(),
            };
            assert_eq!(
                resolve_task_proxy(&ProxyChoice::Inherit, &global)
                    .unwrap()
                    .mode,
                mode
            );
        }
    }
}
