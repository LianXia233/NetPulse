//! 网络/本地传输失败分类与退避策略（独立实现，思路参考 FluxDown 的 net_failure）。
//!
//! 下载重试不能只做固定 `sleep`：连接被重置、DNS 失败、TLS 证书错误、
//! HTTP 429/503 与本地磁盘写满需要完全不同的处置。本模块只读取与语言
//! 无关的信号（OS 错误码、HTTP 状态码、错误来源前缀），并给出：
//! - 是否值得在同一路径重试；
//! - 是否属于应立即终止的本地致命错误；
//! - 按失败类型定制的指数退避（带确定性抖动，避免多线程同时重试）；
//! - CDN 节点冷却时长（坏节点暂时跳过，全部冷却时仍能兜底重试）。

/// 传输失败类别。`Unknown` 覆盖无法识别的错误（仍按普通网络错误重试）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    Unknown,
    Dns,
    Refused,
    ConnectTimeout,
    Unreachable,
    Reset,
    Tls,
    Timeout,
    Interrupted,
    Stalled,
    Connect,
    RateLimited,
    Server,
    Forbidden,
    NotFound,
    Auth,
    HttpClient,
    DiskFull,
    Permission,
    DiskIo,
    FileChanged,
}

impl FailureKind {
    /// 本地磁盘 / 权限 / 源文件变化：重试只会原地打转，应立即失败并保留现场。
    pub const fn is_fatal(self) -> bool {
        matches!(
            self,
            Self::DiskFull | Self::Permission | Self::DiskIo | Self::FileChanged
        )
    }

    /// 同一路径原样重试是否可能成功。TLS / 4xx 类一般是确定性的，换节点才有意义。
    pub const fn retriable_same_path(self) -> bool {
        !matches!(
            self,
            Self::Tls
                | Self::Forbidden
                | Self::NotFound
                | Self::Auth
                | Self::HttpClient
                | Self::DiskFull
                | Self::Permission
                | Self::DiskIo
                | Self::FileChanged
        )
    }
}

/// 解析错误文本里 `os error <n>` 的数字（Linux/Android 与 Windows 通用）。
fn parse_os_error(lower: &str) -> Option<u32> {
    let mut rest = lower;
    while let Some(pos) = rest.find("os error ") {
        let after = &rest[pos + "os error ".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(v) = digits.parse::<u32>() {
            return Some(v);
        }
        rest = after;
    }
    None
}

/// 解析错误文本中的第一个 `HTTP <status>` 状态码。
fn parse_http_status(lower: &str) -> Option<u16> {
    let mut rest = lower;
    while let Some(pos) = rest.find("http ") {
        let after = rest[pos + 5..].trim_start();
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(v) = digits.parse::<u16>() {
            return Some(v);
        }
        rest = &rest[pos + 5..];
    }
    None
}

fn classify_os_code(code: u32) -> Option<FailureKind> {
    match code {
        // 磁盘 / 权限
        28 | 112 => Some(FailureKind::DiskFull),
        1 | 13 | 10013 => Some(FailureKind::Permission),
        // 读超时：Linux socket SO_RCVTIMEO 返回 EAGAIN(11)
        11 | 110 | 10060 => Some(FailureKind::Timeout),
        // 连接被中止 / 重置 / 管道破裂
        32 | 54 | 103 | 104 | 10053 | 10054 | 10058 => Some(FailureKind::Reset),
        // 连接被拒绝
        111 | 10061 => Some(FailureKind::Refused),
        // 网络 / 主机不可达
        101 | 113 | 10051 | 10065 => Some(FailureKind::Unreachable),
        _ => None,
    }
}

/// 对下载 / 请求错误文本做传输层分类。
pub fn classify(msg: &str) -> FailureKind {
    let lower = msg.to_ascii_lowercase();
    let code = parse_os_error(&lower);

    // 显式致命标记与源文件变化（必须排在 HTTP/通用网络判断之前）。
    if lower.contains("[fatal:changed]") || msg.contains("源文件已变化") {
        return FailureKind::FileChanged;
    }
    // 本地磁盘错误优先于任何网络判断，避免把 ENOSPC 当成网络抖动重试。
    if lower.contains("no space left on device")
        || lower.contains("disk full")
        || msg.contains("磁盘空间不足")
        || matches!(code, Some(28 | 112))
    {
        return FailureKind::DiskFull;
    }
    if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("read-only file system")
        || msg.contains("权限不足")
        || matches!(code, Some(1 | 13 | 10013))
    {
        return FailureKind::Permission;
    }
    if msg.contains("超过大小上限") {
        return FailureKind::HttpClient;
    }
    if lower.contains("创建文件失败")
        || lower.contains("写入文件失败")
        || lower.contains("write zero") && !lower.contains("dns")
    {
        return FailureKind::DiskIo;
    }

    if let Some(status) = parse_http_status(&lower) {
        match status {
            401 | 407 => return FailureKind::Auth,
            403 => return FailureKind::Forbidden,
            404 | 410 => return FailureKind::NotFound,
            408 => return FailureKind::Timeout,
            416 => return FailureKind::FileChanged,
            429 => return FailureKind::RateLimited,
            500..=599 => return FailureKind::Server,
            400..=499 => return FailureKind::HttpClient,
            _ => {}
        }
    }

    if lower.contains("tls")
        || lower.contains("rustls")
        || lower.contains("certificate")
        || lower.contains("handshake")
        || msg.contains("证书")
        || msg.contains("握手")
    {
        return FailureKind::Tls;
    }
    if lower.contains("dns")
        || lower.contains("no such host")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("failed to lookup address")
        || msg.contains("域名解析")
        || msg.contains("解析失败")
        || msg.contains("无匹配记录")
    {
        return FailureKind::Dns;
    }
    // 停滞判定必须早于通用超时：45 秒无进展文案本身不含 timeout。
    if msg.contains("无进展") || msg.contains("停滞") || lower.contains("stalled") {
        return FailureKind::Stalled;
    }
    // 建连超时用我们自己的「连接 ... 超时」文案 + 通用 connect/timeout 组合。
    let mentions_connect = lower.contains("connect") || msg.contains("连接");
    let mentions_timeout = lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("timedout")
        || msg.contains("超时");
    if mentions_connect && mentions_timeout {
        return FailureKind::ConnectTimeout;
    }
    if let Some(kind) = code.and_then(classify_os_code) {
        // os error 110/10060 若带「连接」语义已在上方归到建连超时。
        return kind;
    }
    if mentions_timeout || lower.contains("would block") || lower.contains("wouldblock") {
        return FailureKind::Timeout;
    }
    if lower.contains("connection reset")
        || lower.contains("connection aborted")
        || lower.contains("software caused connection abort")
        || lower.contains("broken pipe")
        || lower.contains("connection closed before")
        || lower.contains("unexpected eof")
        || lower.contains("响应体截断")
        || lower.contains("chunk 截断")
        || msg.contains("连接被重置")
        || msg.contains("连接中断")
    {
        return FailureKind::Reset;
    }
    if lower.contains("connection refused")
        || lower.contains("actively refused")
        || msg.contains("拒绝")
    {
        return FailureKind::Refused;
    }
    if lower.contains("network is unreachable")
        || lower.contains("no route to host")
        || lower.contains("host unreachable")
        || lower.contains("network unreachable")
        || msg.contains("不可达")
    {
        return FailureKind::Unreachable;
    }
    if lower.contains("unexpected eof")
        || lower.contains("connection closed")
        || lower.contains("truncated")
        || msg.contains("未完成")
        || msg.contains("截断")
    {
        return FailureKind::Interrupted;
    }
    if mentions_connect || msg.contains("连接失败") || lower.contains("failed to connect") {
        return FailureKind::Connect;
    }
    FailureKind::Unknown
}

/// 是否应立即终止任务（不轮换节点、不重试）。
pub fn is_fatal(msg: &str) -> bool {
    classify(msg).is_fatal()
}

/// 基础退避毫秒数（不含抖动），按失败类别与尝试序号指数增长。
pub fn base_backoff_ms(kind: FailureKind, attempt: u32) -> u64 {
    let exp = attempt.min(6);
    let factor = 1u64 << exp;
    let (base, cap): (u64, u64) = match kind {
        FailureKind::Dns | FailureKind::Tls | FailureKind::NotFound | FailureKind::Auth => (0, 0),
        FailureKind::RateLimited => (800, 8_000),
        FailureKind::Server => (400, 6_000),
        FailureKind::Refused | FailureKind::Unreachable | FailureKind::ConnectTimeout => {
            (250, 4_000)
        }
        FailureKind::Reset
        | FailureKind::Timeout
        | FailureKind::Interrupted
        | FailureKind::Stalled
        | FailureKind::Connect => (150, 3_000),
        FailureKind::Forbidden | FailureKind::HttpClient => (0, 0),
        FailureKind::DiskFull
        | FailureKind::Permission
        | FailureKind::DiskIo
        | FailureKind::FileChanged => (0, 0),
        FailureKind::Unknown => (200, 4_000),
    };
    if base == 0 {
        return 0;
    }
    base.saturating_mul(factor).min(cap)
}

/// 带确定性抖动的退避（± 约 20%）：`seed` 可用 worker 下标，避免多线程同时重试。
pub fn backoff_ms(kind: FailureKind, attempt: u32, seed: u64) -> u64 {
    let base = base_backoff_ms(kind, attempt);
    if base == 0 {
        return 0;
    }
    let spread = (base / 4).max(1);
    let jitter = (seed
        .wrapping_mul(1103515245)
        .wrapping_add(attempt as u64 * 977)
        % (2 * spread))
        .saturating_sub(spread);
    base.saturating_add(jitter)
}

/// 解析 `Retry-After` 头（秒数形式，上限 10 秒），避免 429/503 时过早重试。
pub fn parse_retry_after_ms(value: &str) -> Option<u64> {
    let secs = value.trim().parse::<u64>().ok()?;
    Some(secs.saturating_mul(1000).min(10_000))
}

/// CDN 节点失败后的冷却时长：坏节点暂时跳过，但不永久拉黑。
pub fn node_cooldown_ms(kind: FailureKind, consecutive_fails: u32) -> u64 {
    let exp = consecutive_fails.saturating_sub(1).min(5);
    let factor = 1u64 << exp;
    match kind {
        FailureKind::Tls => 60_000,
        FailureKind::Dns | FailureKind::NotFound | FailureKind::Auth | FailureKind::HttpClient => {
            30_000
        }
        FailureKind::Refused
        | FailureKind::Unreachable
        | FailureKind::ConnectTimeout
        | FailureKind::Connect => (3_000 * factor).min(30_000),
        FailureKind::Forbidden | FailureKind::RateLimited => 3_000,
        FailureKind::Server => (2_000 * factor).min(15_000),
        FailureKind::Reset
        | FailureKind::Timeout
        | FailureKind::Interrupted
        | FailureKind::Stalled => (1_000 * factor).min(8_000),
        FailureKind::Unknown => 1_500,
        FailureKind::DiskFull
        | FailureKind::Permission
        | FailureKind::DiskIo
        | FailureKind::FileChanged => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_error_103_is_retriable_reset() {
        let msg = "读取响应失败: Software caused connection abort (os error 103)";
        assert_eq!(classify(msg), FailureKind::Reset);
        assert!(!is_fatal(msg));
        assert!(FailureKind::Reset.retriable_same_path());
        assert!(backoff_ms(FailureKind::Reset, 0, 3) > 0);
    }

    #[test]
    fn windows_reset_and_refused_codes_map() {
        assert_eq!(classify("read error (os error 10054)"), FailureKind::Reset);
        assert_eq!(
            classify("connect failed (os error 10061)"),
            FailureKind::Refused
        );
        assert_eq!(
            classify("connect failed (os error 10060)"),
            FailureKind::Timeout
        );
    }

    #[test]
    fn disk_errors_are_fatal_and_not_retried() {
        let msg = "No space left on device (os error 28)";
        assert_eq!(classify(msg), FailureKind::DiskFull);
        assert!(is_fatal(msg));
        assert_eq!(base_backoff_ms(FailureKind::DiskFull, 2), 0);
        assert!(is_fatal("创建文件失败: Permission denied (os error 13)"));
        assert_eq!(
            classify("创建文件失败: Permission denied (os error 13)"),
            FailureKind::Permission
        );
    }

    #[test]
    fn tls_not_retriable_same_path() {
        assert_eq!(
            classify("TLS 握手失败: invalid peer certificate"),
            FailureKind::Tls
        );
        assert!(!FailureKind::Tls.retriable_same_path());
    }

    #[test]
    fn http_status_classification() {
        assert_eq!(classify("HTTP 429 (https://x)"), FailureKind::RateLimited);
        assert_eq!(classify("HTTP 503 (https://x)"), FailureKind::Server);
        assert_eq!(classify("HTTP 404 (https://x)"), FailureKind::NotFound);
        assert_eq!(classify("HEAD HTTP 403"), FailureKind::Forbidden);
        assert_eq!(classify("HTTP 401 (https://x)"), FailureKind::Auth);
        assert_eq!(classify("HTTP 418 (https://x)"), FailureKind::HttpClient);
        assert_eq!(
            classify("Range 起点不符: bytes 0-1/10"),
            FailureKind::Unknown
        );
    }

    #[test]
    fn timeout_kinds_are_distinguished() {
        assert_eq!(
            classify("连接 1.2.3.4:443 超时"),
            FailureKind::ConnectTimeout
        );
        assert_eq!(
            classify("读取响应失败: timout timeout"),
            FailureKind::Timeout
        );
        assert_eq!(
            classify("读取响应失败: Resource temporarily unavailable (os error 11)"),
            FailureKind::Timeout
        );
        assert_eq!(classify("连续 45 秒无进展，已停止"), FailureKind::Stalled);
    }

    #[test]
    fn source_changed_is_fatal() {
        for msg in [
            "源文件已变化 [fatal:changed]",
            "Content-Range 长度不符 [fatal:changed]",
            "HTTP 416 (https://x)",
        ] {
            assert!(is_fatal(msg), "{msg}");
            assert!(!classify(msg).retriable_same_path());
        }
    }

    #[test]
    fn retry_after_and_backoff_are_bounded() {
        assert_eq!(parse_retry_after_ms("2"), Some(2000));
        assert_eq!(parse_retry_after_ms("120"), Some(10_000));
        assert_eq!(parse_retry_after_ms("not-a-number"), None);
        assert_eq!(base_backoff_ms(FailureKind::RateLimited, 0), 800);
        assert_eq!(base_backoff_ms(FailureKind::RateLimited, 10), 8_000);
        assert_eq!(base_backoff_ms(FailureKind::Tls, 0), 0);
        // 抖动保持在基础值 ±25% 内。
        for seed in 0..20 {
            let v = backoff_ms(FailureKind::Reset, 1, seed);
            assert!((225..=375).contains(&v), "seed={seed} v={v}");
        }
    }

    #[test]
    fn cooldown_grows_and_tls_longer() {
        assert_eq!(node_cooldown_ms(FailureKind::Reset, 1), 1_000);
        assert_eq!(node_cooldown_ms(FailureKind::Reset, 4), 8_000);
        assert_eq!(node_cooldown_ms(FailureKind::Reset, 99), 8_000);
        assert_eq!(node_cooldown_ms(FailureKind::Tls, 1), 60_000);
        assert_eq!(node_cooldown_ms(FailureKind::DiskFull, 3), 0);
    }
}
