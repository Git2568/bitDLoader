//! 用户输入解析与创建请求校验。

use std::{path::Path, str::FromStr};

use percent_encoding::percent_decode_str;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use crate::core::{
    ChecksumAlgorithm, CreateTaskRequest, HttpHeader, ProtocolSpec, ProxyChoice, TaskError,
    TaskErrorCode, TaskErrorStage, TaskPriority,
};

const MAX_HEADERS: usize = 64;
const MAX_HEADER_BYTES: usize = 32 * 1024;

/// 已识别的下载输入；BT 仅识别磁力链接，尚不创建下载任务。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedDownloadInput {
    pub protocol: String,
    pub url: String,
    pub suggested_name: String,
}

/// Classify the home-page input without making a network request.
pub fn parse_download_input(input: &str) -> Result<ParsedDownloadInput, TaskError> {
    let trimmed = input.trim();
    let url = Url::parse(trimmed).map_err(|_| invalid("请输入 HTTP、HTTPS 链接或 BT 磁力链"))?;
    if url.scheme() != "magnet" {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid("仅支持 HTTP、HTTPS 链接或 BT 磁力链"));
        }
        return parse_http_input(trimmed);
    }
    if url.host_str().is_some()
        || !url.path().is_empty()
        || !url
            .query_pairs()
            .any(|(key, value)| key == "xt" && valid_bt_topic(&value))
    {
        return Err(invalid("磁力链缺少有效的资源标识"));
    }
    let suggested_name = url
        .query_pairs()
        .find(|(key, value)| key == "dn" && !value.trim().is_empty())
        .map(|(_, value)| sanitize_filename(&value))
        .unwrap_or_default();
    Ok(ParsedDownloadInput {
        protocol: "bt".into(),
        url: url.to_string(),
        suggested_name,
    })
}

// BEP 9 magnet topics: https://www.bittorrent.org/beps/bep_0009.html
// v2 uses a full SHA-256 multihash (0x12 algorithm, 0x20 digest length).
fn valid_bt_topic(topic: &str) -> bool {
    let topic = topic.to_ascii_lowercase();
    if let Some(hash) = topic.strip_prefix("urn:btih:") {
        return (hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            || (hash.len() == 32
                && hash
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || matches!(byte, b'2'..=b'7')));
    }
    if let Some(hash) = topic.strip_prefix("urn:btmh:") {
        return hash.len() == 68
            && hash.starts_with("1220")
            && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    false
}

/// 解析 HTTP(S) 输入，不执行网络请求。
pub fn parse_http_input(input: &str) -> Result<ParsedDownloadInput, TaskError> {
    let trimmed = input.trim();
    let mut url = Url::parse(trimmed).map_err(|e| invalid(format!("URL 无效：{e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid("只接受 HTTP 或 HTTPS URL"));
    }
    if url.host_str().is_none() {
        return Err(invalid("URL 缺少主机名"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid("URL 不得包含账号密码，请改用 Authorization 请求头"));
    }
    let suggested_name = url
        .path_segments()
        .and_then(|segments| segments.filter(|segment| !segment.is_empty()).next_back())
        .map(|segment| sanitize_filename(&percent_decode_str(segment).decode_utf8_lossy()))
        .unwrap_or_else(|| "download.bin".to_string());
    url.set_fragment(None);
    Ok(ParsedDownloadInput {
        protocol: "http".to_string(),
        url: url.to_string(),
        suggested_name,
    })
}

/// 将来源名称清洗为单个 Windows 安全文件名。
pub fn sanitize_filename(raw: &str) -> String {
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut value = basename
        .chars()
        .filter(|ch| !ch.is_control() && !matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect::<String>();
    value = value.trim_end_matches([' ', '.']).to_string();
    if value.is_empty() || value == "." || value == ".." {
        return "download.bin".to_string();
    }
    if is_reserved_device_name(&value) {
        value.insert(0, '_');
    }
    limit_filename_length(value)
}

/// 校验并规范创建请求；本轮不进行网络探测或目录创建。
pub fn validate_create_request(request: &mut CreateTaskRequest) -> Result<(), TaskError> {
    let target = &request.spec.target;
    if target.directory.as_os_str().is_empty() || !target.directory.is_absolute() {
        return Err(invalid("输出目录必须是非空绝对路径"));
    }
    if let Some(name) = target.name.as_deref() {
        if name.is_empty() || sanitize_filename(name) != name {
            return Err(invalid("输出名称必须是合法的单个文件名"));
        }
    }
    if request.spec.options.start_paused || request.spec.options.priority != TaskPriority::Normal {
        return Err(invalid("当前版本只支持立即启动和 Normal 优先级"));
    }
    if matches!(request.spec.options.proxy, ProxyChoice::Profile(_)) {
        return Err(invalid("当前版本不支持代理配置 Profile"));
    }
    if let ProxyChoice::Custom(address) = &mut request.spec.options.proxy {
        *address = crate::network_settings::normalize_proxy_address(address)?;
    }

    let ProtocolSpec::Http { url, options } = &mut request.spec.protocol else {
        return Err(invalid("当前版本只接受 HTTP 协议"));
    };
    let parsed = parse_http_input(url)?;
    *url = parsed.url;
    if options
        .max_connections
        .is_some_and(|value| !matches!(value.get(), 1 | 2 | 4))
    {
        return Err(invalid("下载连接数 maxConnections 只允许 1、2、4，或省略以自动选择"));
    }
    if options.max_retries.is_some_and(|value| value > 10) {
        return Err(invalid("maxRetries 必须为 0 到 10，或省略以继承全局配置"));
    }
    validate_headers(&options.headers)?;
    validate_checksum(&mut request.spec.checksum)?;
    Ok(())
}

fn validate_headers(headers: &[HttpHeader]) -> Result<(), TaskError> {
    if headers.len() > MAX_HEADERS {
        return Err(invalid("请求头数量不能超过 64"));
    }
    let mut total = 0usize;
    let mut has_referer = false;
    for header in headers {
        let name = reqwest::header::HeaderName::from_str(&header.name)
            .map_err(|e| invalid(format!("请求头名称无效：{e}")))?;
        let _ = reqwest::header::HeaderValue::from_str(&header.value)
            .map_err(|e| invalid(format!("请求头值无效：{e}")))?;
        if name == reqwest::header::REFERER {
            if has_referer {
                return Err(invalid("来源网页（Referer）只能填写一项，请移除重复请求头"));
            }
            has_referer = true;
            let referer = Url::parse(&header.value)
                .map_err(|_| invalid("来源网页（Referer）必须是有效的 HTTP 或 HTTPS 网页地址"))?;
            if !matches!(referer.scheme(), "http" | "https")
                || referer.host_str().is_none()
                || !referer.username().is_empty()
                || referer.password().is_some()
                || referer.fragment().is_some()
            {
                return Err(invalid(
                    "来源网页（Referer）必须是 HTTP 或 HTTPS 地址，且不含账号密码或片段",
                ));
            }
        }
        if matches!(
            name.as_str(),
            "range"
                | "if-range"
                | "if-match"
                | "if-none-match"
                | "if-modified-since"
                | "if-unmodified-since"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "accept-encoding"
        ) {
            return Err(invalid(format!("不允许覆盖请求头：{}", name.as_str())));
        }
        total = total
            .saturating_add(header.name.len())
            .saturating_add(header.value.len());
        if total > MAX_HEADER_BYTES {
            return Err(invalid("请求头总大小不能超过 32 KiB"));
        }
    }
    Ok(())
}

fn validate_checksum(checksum: &mut Option<crate::core::ChecksumSpec>) -> Result<(), TaskError> {
    let Some(checksum) = checksum else {
        return Ok(());
    };
    let expected = checksum.expected.trim();
    let length = match checksum.algorithm {
        ChecksumAlgorithm::Md5 => 32,
        ChecksumAlgorithm::Sha256 => 64,
    };
    if expected.len() != length
        || !expected.is_ascii()
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid("校验值必须是指定长度的 ASCII 十六进制字符串"));
    }
    checksum.expected = expected.to_ascii_lowercase();
    Ok(())
}

fn is_reserved_device_name(value: &str) -> bool {
    let stem = value.split('.').next().unwrap_or(value);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn limit_filename_length(mut value: String) -> String {
    const MAX_FILENAME_CHARS: usize = 240;
    if value.chars().count() <= MAX_FILENAME_CHARS {
        return value;
    }
    let extension = Path::new(&value)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let keep = MAX_FILENAME_CHARS.saturating_sub(extension.chars().count());
    let prefix: String = value.chars().take(keep).collect();
    value = format!("{prefix}{extension}");
    value.trim_end_matches([' ', '.']).to_string()
}

fn invalid(message: impl Into<String>) -> TaskError {
    TaskError {
        code: TaskErrorCode::InvalidInput,
        stage: TaskErrorStage::Preparing,
        message: message.into(),
        detail: None,
        retryable: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        ChecksumAlgorithm, ChecksumSpec, CreateTaskRequest, HttpOptions, SaveTarget, TaskOptions,
        TaskSpec,
    };

    fn request(url: &str) -> CreateTaskRequest {
        CreateTaskRequest {
            spec: TaskSpec {
                target: SaveTarget {
                    directory: Path::new("C:\\Downloads").to_path_buf(),
                    name: None,
                },
                options: TaskOptions::default(),
                protocol: ProtocolSpec::Http {
                    url: url.to_string(),
                    options: HttpOptions::default(),
                },
                checksum: None,
            },
        }
    }

    #[test]
    fn parses_http_and_removes_fragment() {
        let parsed = parse_http_input(" https://example.com/a%20file.iso#part ").unwrap();
        assert_eq!(parsed.protocol, "http");
        assert_eq!(parsed.url, "https://example.com/a%20file.iso");
        assert_eq!(parsed.suggested_name, "a file.iso");
    }

    #[test]
    fn accepts_automatic_and_supported_http_connection_counts() {
        for connections in [None, Some(1), Some(2), Some(4)] {
            let mut req = request("https://example.com/file");
            if let ProtocolSpec::Http { options, .. } = &mut req.spec.protocol {
                options.max_connections = connections.and_then(std::num::NonZeroU16::new);
            }
            validate_create_request(&mut req).unwrap();
            if let ProtocolSpec::Http { options, .. } = req.spec.protocol {
                assert_eq!(options.max_connections.map(|value| value.get()), connections);
            }
        }
    }

    #[test]
    fn rejects_unsupported_http_connection_counts() {
        for connections in [3, 5, 8, u16::MAX] {
            let mut req = request("https://example.com/file");
            if let ProtocolSpec::Http { options, .. } = &mut req.spec.protocol {
                options.max_connections = std::num::NonZeroU16::new(connections);
            }
            let error = validate_create_request(&mut req).unwrap_err();
            assert!(error.message.contains("maxConnections"));
        }
    }

    #[test]
    fn normalizes_and_persists_task_manual_proxy() {
        let mut req = request("https://example.com/file");
        req.spec.options.proxy = ProxyChoice::Custom("127.0.0.1:7890".into());
        validate_create_request(&mut req).unwrap();
        assert_eq!(
            req.spec.options.proxy,
            ProxyChoice::Custom("http://127.0.0.1:7890/".into())
        );
        let root = tempfile::tempdir().unwrap();
        let store = crate::storage::TaskStore::new(root.path().to_path_buf()).unwrap();
        let task = crate::core::TaskSnapshot::new(crate::core::TaskId::new("proxy-task"), req.spec);
        store.save_task(&task).unwrap();
        let reopened = crate::storage::TaskStore::new(root.path().to_path_buf()).unwrap();
        assert_eq!(
            reopened.load_task(&task.id).unwrap().spec.options.proxy,
            task.spec.options.proxy
        );
        assert_eq!(
            serde_json::to_value(&task.spec.options.proxy).unwrap(),
            serde_json::json!({
                "type": "custom", "value": "http://127.0.0.1:7890/"
            })
        );
    }

    #[test]
    fn validates_source_page_and_rejects_duplicate_referer() {
        let valid = HttpHeader {
            name: "rEfErEr".into(),
            value: "https://source.example/watch?id=7".into(),
        };
        assert!(validate_headers(&[valid.clone()]).is_ok());
        assert!(validate_headers(&[valid.clone(), valid.clone()]).is_err());
        for value in [
            "not-a-url",
            "file:///private/file",
            "https://user:password@source.example/",
            "https://source.example/watch#private-fragment",
            "https://source.example/\r\nInjected: value",
        ] {
            assert!(validate_headers(&[HttpHeader {
                value: value.into(),
                ..valid.clone()
            }])
            .is_err());
        }
    }

    #[test]
    fn rejects_credentials_and_bad_headers() {
        assert!(parse_http_input("https://user:pass@example.com/a").is_err());
        let mut req = request("https://example.com/a");
        if let ProtocolSpec::Http { options, .. } = &mut req.spec.protocol {
            options.headers.push(HttpHeader {
                name: "Range".into(),
                value: "bytes=0-1".into(),
            });
        }
        assert!(validate_create_request(&mut req).is_err());
    }

    #[test]
    fn validates_and_normalizes_checksums() {
        let mut md5 = request("https://example.com/a");
        md5.spec.checksum = Some(ChecksumSpec {
            algorithm: ChecksumAlgorithm::Md5,
            expected: "AAaa00112233445566778899aabbccdd".into(),
        });
        validate_create_request(&mut md5).unwrap();
        assert_eq!(
            md5.spec.checksum.unwrap().expected,
            "aaaa00112233445566778899aabbccdd"
        );

        let mut sha = request("https://example.com/a");
        sha.spec.checksum = Some(ChecksumSpec {
            algorithm: ChecksumAlgorithm::Sha256,
            expected: "a".repeat(64),
        });
        assert!(validate_create_request(&mut sha).is_ok());

        for (algorithm, expected) in [
            (ChecksumAlgorithm::Md5, "a".repeat(31)),
            (ChecksumAlgorithm::Sha256, "a".repeat(63)),
            (ChecksumAlgorithm::Md5, "g".repeat(32)),
        ] {
            let mut invalid_request = request("https://example.com/a");
            invalid_request.spec.checksum = Some(ChecksumSpec {
                algorithm,
                expected,
            });
            assert!(validate_create_request(&mut invalid_request).is_err());
        }
    }

    #[test]
    fn sanitizes_paths_and_device_names() {
        assert_eq!(sanitize_filename("..\\CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("../"), "download.bin");
    }
}
