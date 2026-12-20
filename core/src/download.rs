//! 下载引擎：多 CDN IP 池、动态分段、多连接、断点续传与分块可视化。
//!
//! 每个工作线程绑定一个由 DNS 解析得到的 CDN 节点 IP；失败时在 IP 池内轮换重试。

use crate::dl_sched;
use crate::dns;
use crate::http::{parse_bind, parse_url, send, Req, ResolveCache};
use crate::netfail::{self, FailureKind};
use crate::{new_task, spawn_task, Task};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::IpAddr;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};

#[derive(Clone)]
pub struct CdnEntry {
    pub url: String,
    pub ip: String,
    pub dns: String,
    pub ms: u128,
    /// 该 IP 由第几台 DNS 解析得到；`usize::MAX` 表示解析失败（留给系统解析兜底）。
    /// 工作线程据此「只用自己那台 DNS 的节点」，并在线程之间摊开 DNS 压力。
    pub dns_idx: usize,
}

pub struct WorkerStat {
    pub id: usize,
    pub ip: Mutex<String>,
    pub dns: Mutex<String>,
    /// 该线程首选的 DNS 下标（配置列表序）；None 表示没有可用自定义 DNS。
    pub dns_pref: Mutex<Option<usize>>,
    pub cdn: Mutex<String>,
    pub bytes: AtomicU64,
    pub last_bytes: AtomicU64,
    pub speed_kbps: AtomicU64,
    pub chunks: AtomicU64,
    pub state: Mutex<String>,
    pub last_error: Mutex<String>,
    /// 该线程首次拿到分段时的 UNIX 毫秒时间戳；0 表示尚未开始。
    /// 详情页据此计算平均速度，和瞬时速度一起展示。
    pub started_ms: AtomicU64,
    /// 该线程累计的失败次数（含自动重试），用于区分「慢」和「不稳」。
    pub errs: AtomicU64,
}

impl WorkerStat {
    fn new(id: usize) -> Self {
        Self {
            id,
            ip: Mutex::new(String::new()),
            dns: Mutex::new(String::new()),
            dns_pref: Mutex::new(None),
            cdn: Mutex::new(String::new()),
            bytes: AtomicU64::new(0),
            last_bytes: AtomicU64::new(0),
            speed_kbps: AtomicU64::new(0),
            chunks: AtomicU64::new(0),
            state: Mutex::new("待命".into()),
            last_error: Mutex::new(String::new()),
            started_ms: AtomicU64::new(0),
            errs: AtomicU64::new(0),
        }
    }
}

pub struct DlState {
    pub url: String,
    pub mirrors: Vec<String>,
    pub headers: Vec<(String, String)>,
    pub dns: Vec<String>,
    pub connections: usize,
    pub block_kb: u32,
    pub retries: u32,
    pub name: Mutex<String>,
    pub dir: String,
    pub kind: Mutex<String>,
    pub parts_total: AtomicU64,
    pub parts_done: AtomicU64,
    pub size: AtomicU64,
    pub done: AtomicU64,
    pub speed_kbps: AtomicU64,
    pub status: Mutex<String>,
    pub error: Mutex<Option<String>>,
    pub data_path: Mutex<PathBuf>,
    pub meta_path: Mutex<PathBuf>,
    pub final_path: Mutex<PathBuf>,
    pub chunk_bounds: Mutex<Vec<(u64, u64)>>,
    #[allow(clippy::type_complexity)]
    pub chunk_done: Mutex<Option<Arc<Mutex<Vec<Arc<AtomicU64>>>>>>,
    /// 详情页专用聚合快照，最多 160 格；避免每次 detail 都遍历全部分块。
    pub cells: Mutex<Vec<(u64, u64, u64, u64)>>,
    pub resume: bool,
    pub chunk_size: AtomicU64,
    pub cdn: Mutex<Vec<CdnEntry>>,
    pub workers: Mutex<Vec<Arc<WorkerStat>>>,
    /// 服务器拒绝多连接（403/429）后动态下调的并发上限。
    pub conn_cap: AtomicUsize,
    /// 探测拿到的校验信息，用于判断续传是否仍然有效。
    pub etag: Mutex<Option<String>>,
    pub last_modified: Mutex<Option<String>>,
    pub target_key: String,
    /// dl_delete 请求删除文件时置位，由任务线程退出时统一清理，避免误删仍在写入的文件。
    pub delete_on_exit: AtomicBool,
    /// 用户主动「停止」标记：取消时据此区分 stopped（停止）与 paused（暂停），
    /// 两者的临时文件与分块进度都会保留，后续可从头/断点重试。
    pub stop_requested: AtomicBool,
}

fn cancel_status(stop_requested: bool) -> &'static str {
    if stop_requested {
        "stopped"
    } else {
        "paused"
    }
}

fn state_name(state: &DlState) -> String {
    state.name.lock().unwrap().clone()
}

/// 最终落盘文件名与最初请求不同（同名追加序号）时，同步任务展示名与最终路径。
fn update_saved_location(state: &DlState, saved: &Path) {
    *state.final_path.lock().unwrap() = saved.to_path_buf();
    if let Some(n) = saved.file_name() {
        *state.name.lock().unwrap() = n.to_string_lossy().to_string();
    }
}

fn finish_cancelled(state: &DlState, task: &Task, summary: Value) {
    let st = cancel_status(state.stop_requested.load(Ordering::Relaxed));
    *state.status.lock().unwrap() = st.into();
    task.finish(st, summary);
}

static DLS: OnceLock<Mutex<HashMap<String, Arc<DlState>>>> = OnceLock::new();

fn dls() -> &'static Mutex<HashMap<String, Arc<DlState>>> {
    DLS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 批量解析资源接口时可能一次加入几十个任务；
/// 全局最多同时跑 DL_MAX_ACTIVE 个（默认 3，可调 1~10），其余排队，避免多任务占满连接把手机拖死。
static DL_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static DL_MAX_ACTIVE: AtomicUsize = AtomicUsize::new(3);

/// 同时运行的下载任务数上限的硬上限。
pub const DL_MAX_ACTIVE_LIMIT: usize = 10;

/// 设置同时下载任务数（1~10），对已在排队和新加入的任务立即生效。
pub fn set_max_active(args: &Value) -> Result<Value, String> {
    let raw = args["max_active"].as_u64().ok_or("缺少 max_active 参数")?;
    let v = (raw as usize).clamp(1, DL_MAX_ACTIVE_LIMIT);
    DL_MAX_ACTIVE.store(v, Ordering::Relaxed);
    Ok(json!({"ok": true, "max_active": v}))
}

/// 当前的同时下载任务数上限。
pub fn max_active() -> usize {
    DL_MAX_ACTIVE
        .load(Ordering::Relaxed)
        .clamp(1, DL_MAX_ACTIVE_LIMIT)
}

/// 暂停任务：保留分块进度与临时文件，状态最终落到 paused。
pub fn pause(args: &Value) -> Result<Value, String> {
    request_cancel(args, false)
}

/// 停止任务：保留已下载分块，状态最终落到 stopped，可与 paused 区分展示、后续重试。
pub fn stop(args: &Value) -> Result<Value, String> {
    request_cancel(args, true)
}

fn request_cancel(args: &Value, stop: bool) -> Result<Value, String> {
    let id = args["id"].as_str().ok_or("缺少 id")?;
    let state = dls()
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| "任务不存在".to_string())?;
    let cur = state.status.lock().unwrap().clone();
    // 已结束的任务（完成/失败/暂停/停止）不做任何事，返回当前状态。
    if matches!(
        cur.as_str(),
        "done" | "error" | "paused" | "stopped" | "cancelled"
    ) {
        return Ok(json!({"id": id, "status": cur}));
    }
    if stop {
        state.stop_requested.store(true, Ordering::Relaxed);
    }
    if let Ok(task) = crate::get_task(id) {
        task.cancel.store(true, Ordering::Relaxed);
        task.set_status(if stop { "stopping" } else { "pausing" });
    }
    Ok(json!({"id": id, "status": if stop { "stopping" } else { "pausing" }}))
}
struct DlRunGuard;
impl Drop for DlRunGuard {
    fn drop(&mut self) {
        DL_ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// 正在写入的目标文件集合：同一最终路径只允许一个活跃任务，
/// 避免两个任务共用临时文件互相写坏。
static TARGETS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn targets() -> &'static Mutex<HashSet<String>> {
    TARGETS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn reserve_target(key: &str) -> Result<(), String> {
    let mut set = targets().lock().unwrap();
    if !set.insert(key.to_string()) {
        return Err("同名文件正在下载，请等待完成或修改文件名".into());
    }
    Ok(())
}

fn release_target(key: &str) {
    targets().lock().unwrap().remove(key);
}

struct TargetLease {
    key: String,
}
impl TargetLease {
    fn take(key: &str) -> Self {
        Self {
            key: key.to_string(),
        }
    }
}
impl Drop for TargetLease {
    fn drop(&mut self) {
        release_target(&self.key);
    }
}

/// 任务线程退出时清理临时文件；只在线程真正停止后执行，避免删除仍在写入的文件。
struct DlCleanup {
    state: Arc<DlState>,
    data: PathBuf,
    meta: PathBuf,
}
impl Drop for DlCleanup {
    fn drop(&mut self) {
        if self.state.delete_on_exit.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&self.data);
            let _ = fs::remove_file(&self.meta);
        }
    }
}

/// 按字符而不是字节截断，避免破坏 UTF-8 边界导致 panic。
fn sanitize(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_control() || "/\\:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(80)
        .collect();
    out = out.trim().trim_matches('.').to_string();
    if out.is_empty() {
        out = "download.bin".into();
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn name_from_url(u: &str) -> String {
    let path = u.split('?').next().unwrap_or(u);
    let last = path.rsplit('/').next().unwrap_or("");
    if last.is_empty() || last.contains("__down") {
        "netpulse_download.bin".into()
    } else {
        sanitize(&percent_decode(last))
    }
}

/// 稳定的短哈希，用于让不同 URL 的同名文件拥有独立临时文件。
fn url_hash(url: &str, name: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.as_bytes().iter().chain(name.as_bytes()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

/// 目标文件重名时生成 "name (1).ext"，绝不静默覆盖已有文件。
fn name_taken(dir: &Path, candidate: &str) -> bool {
    let path = dir.join(candidate);
    if path.exists() {
        return true;
    }
    let key = path.to_string_lossy().to_string();
    targets().lock().unwrap().contains(&key)
}

/// 同名文件已存在（或同名任务正在下载）时，在文件名后追加序号，如 `video (1).mp4`。
fn unique_final_name(dir: &Path, name: &str) -> String {
    if !name_taken(dir, name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{}", e)),
        _ => (name, String::new()),
    };
    for i in 1..=9999 {
        let candidate = format!("{} ({}){}", stem, i, ext);
        if !name_taken(dir, &candidate) {
            return candidate;
        }
    }
    format!("{} ({}){}", stem, now_secs(), ext)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 把已写完的临时文件落成正式文件。
/// 遇到同名文件（成品、目录或正在写入的同名任务）时，保留原文件并把新文件
/// 命名为 `名称 (1).扩展名` 这类带序号的名字，绝不覆盖用户已有文件；
/// rename 失败时退化为复制 + 删除临时文件，避免「进度 100% 却失败」。
fn finalize_file(data_path: &Path, final_path: &Path, meta_path: &Path) -> Result<PathBuf, String> {
    let mut dest = final_path.to_path_buf();
    if dest.exists() {
        if let (Some(dir), Some(fname)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str()))
        {
            dest = dir.join(unique_final_name(dir, fname));
        }
    }
    if fs::rename(data_path, &dest).is_err() && data_path.exists() {
        if let (Some(dir), Some(fname)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str()))
        {
            // 目标在收尾期间被占用时再次避让，避免覆盖。
            if name_taken(dir, fname) {
                dest = dir.join(unique_final_name(dir, fname));
            }
        }
        fs::copy(data_path, &dest).map_err(|e| format!("复制到最终文件失败: {}", e))?;
        if let Ok(f) = File::open(&dest) {
            let _ = f.sync_all();
        }
        let _ = fs::remove_file(data_path);
    }
    if !dest.is_file() {
        return Err("最终文件不存在".into());
    }
    let _ = fs::remove_file(meta_path);
    Ok(dest)
}

/// 断点续传时若本地分块已全部写完，直接本地收尾，不再依赖网络探测。
/// 这样即使上次卡在「100% 但改名失败」，重试也能离线把文件落盘。
fn try_finalize_local(
    state: &DlState,
    data_path: &Path,
    meta_path: &Path,
    final_path: &Path,
) -> Option<(u64, PathBuf)> {
    if !state.resume {
        return None;
    }
    let meta: Value = serde_json::from_str(&fs::read_to_string(meta_path).ok()?).ok()?;
    if meta["url"].as_str()? != state.url {
        return None;
    }
    let size = meta["size"].as_u64()?;
    if size == 0 {
        return None;
    }
    let chunks = meta["chunks"].as_array()?;
    let mut bounds = Vec::with_capacity(chunks.len());
    let mut done = 0u64;
    for c in chunks {
        let s = c["start"].as_u64()?;
        let e = c["end"].as_u64()?;
        let len = e.checked_sub(s)?.checked_add(1)?;
        if c["done"].as_u64().unwrap_or(0) < len {
            return None;
        }
        bounds.push((s, e));
        done = done.saturating_add(len);
    }
    if done < size || validate_coverage(&bounds, size).is_err() {
        return None;
    }
    if data_path.metadata().ok()?.len() < size {
        return None;
    }
    let saved = finalize_file(data_path, final_path, meta_path).ok()?;
    Some((size, saved))
}

/// FluxDown 风格的分段不变量：所有分段必须恰好覆盖 [0, size)。
fn validate_coverage(bounds: &[(u64, u64)], size: u64) -> Result<(), String> {
    if size == 0 || bounds.is_empty() {
        return Err("分段为空".into());
    }
    let mut sorted: Vec<(u64, u64)> = bounds.to_vec();
    sorted.sort_by_key(|(s, _)| *s);
    if sorted[0].0 != 0 {
        return Err(format!("首段起点为 {}，应为 0", sorted[0].0));
    }
    if sorted[sorted.len() - 1].1 != size - 1 {
        return Err(format!(
            "末段终点为 {}，应为 {}",
            sorted[sorted.len() - 1].1,
            size - 1
        ));
    }
    for w in sorted.windows(2) {
        if w[0].1.checked_add(1) != Some(w[1].0) {
            return Err(format!("分段不连续/重叠: {} 与 {}", w[0].1, w[1].0));
        }
    }
    let total: u64 = sorted.iter().map(|(s, e)| e - s + 1).sum();
    if total != size {
        return Err(format!("分段总长 {} != {}", total, size));
    }
    Ok(())
}

/// 解析资源清单 JSON（例如游戏启动器的 resource?key=... 接口），
/// 递归提取所有 path/url/download 字段中的直连地址；不预制任何 URL。
pub fn resolve_resource_links(args: &Value) -> Result<Value, String> {
    let url = args["url"].as_str().ok_or("缺少资源地址")?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("资源地址必须是 HTTP(S)".into());
    }
    let mut req = Req::new("GET", url);
    req.read_timeout = Duration::from_secs(12);
    req.connect_timeout = Duration::from_secs(6);
    req.headers
        .push(("Accept".into(), "application/json".into()));
    if let Some(o) = args["headers"].as_object() {
        for (k, v) in o {
            if let Some(v) = v.as_str() {
                if !k.is_empty() && !v.is_empty() {
                    req.headers.push((k.clone(), v.to_string()));
                }
            }
        }
    }
    let cache = ResolveCache::new(Vec::new(), Duration::from_secs(6));
    let resp = send(&req, &cache)?;
    if resp.status != 200 {
        return Err(format!("资源接口 HTTP {}", resp.status));
    }
    let mut body = String::new();
    resp.reader
        .take(16 * 1024 * 1024)
        .read_to_string(&mut body)
        .map_err(|e| e.to_string())?;
    let root: Value = serde_json::from_str(body.trim()).map_err(|e| format!("不是 JSON: {}", e))?;
    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    fn walk(
        v: &Value,
        out: &mut Vec<Value>,
        seen: &mut std::collections::HashSet<String>,
        name_hint: &str,
        size_hint: Option<u64>,
    ) {
        match v {
            Value::Object(map) => {
                let name = map
                    .get("name")
                    .and_then(|x| x.as_str())
                    .filter(|x| !x.is_empty())
                    .unwrap_or(name_hint);
                let size = map
                    .get("size")
                    .and_then(|x| {
                        x.as_u64()
                            .or_else(|| x.as_str().and_then(|s| s.parse::<u64>().ok()))
                    })
                    .or(size_hint);
                for (k, val) in map {
                    let lk = k.to_ascii_lowercase();
                    if let Some(u) = val.as_str() {
                        if u.starts_with("http://") || u.starts_with("https://") {
                            let is_download = lk == "path"
                                || lk == "url"
                                || lk == "download"
                                || lk == "download_url"
                                || lk == "downloadurl"
                                || lk == "download_path"
                                || lk == "downloadpath";
                            if is_download && seen.insert(u.to_string()) {
                                let mut n = name.to_string();
                                if n.is_empty() {
                                    n = u
                                        .split('?')
                                        .next()
                                        .unwrap_or(u)
                                        .rsplit('/')
                                        .next()
                                        .unwrap_or("download.bin")
                                        .to_string();
                                }
                                out.push(json!({
                                    "url": u,
                                    "name": sanitize(&n),
                                    "size": size,
                                    "key": k,
                                }));
                            }
                        }
                    } else {
                        walk(val, out, seen, name, size);
                    }
                }
            }
            Value::Array(a) => {
                for item in a {
                    walk(item, out, seen, name_hint, size_hint);
                }
            }
            _ => {}
        }
    }
    walk(&root, &mut out, &mut seen, "", None);
    if out.is_empty() {
        return Err("JSON 中没有找到下载直连（path/url 字段）".into());
    }
    Ok(json!({"items": out, "count": out.len()}))
}

fn parse_content_range(v: &str) -> Option<u64> {
    // bytes 0-0/12345 或 bytes */12345
    let total = v.rsplit('/').next()?.trim();
    total.parse::<u64>().ok()
}

/// ETag 弱比较：忽略 `W/` 前缀与首尾空白，避免同一对象的强弱标签差异误判。
fn etag_equivalent(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        let t = s.trim();
        t.strip_prefix("W/")
            .or_else(|| t.strip_prefix("w/"))
            .unwrap_or(t)
            .trim()
    }
    norm(a) == norm(b)
}

/// 完整解析 206 响应的 `Content-Range: bytes start-end/total`（total 可为 `*`）。
fn parse_content_range_parts(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let body = v.trim().strip_prefix("bytes ")?.trim();
    let (range, total) = body.split_once('/')?;
    let (a, b) = range.split_once('-')?;
    let start = a.trim().parse::<u64>().ok()?;
    let end = b.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    Some((start, end, total))
}

/// 目录所在文件系统的可用字节数（statvfs 失败时返回 None，不阻断下载）。
fn disk_available_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Some((st.f_bavail as u64).saturating_mul(unit))
}

/// 落盘前预检可用空间：临时文件已实际占用的块不算缺口，并保留 4MB 余量。
fn ensure_disk_space(dir: &Path, data_path: &Path, size: u64) -> Result<(), String> {
    let Some(avail) = disk_available_bytes(dir) else {
        return Ok(());
    };
    let allocated = fs::metadata(data_path)
        .map(|m| m.blocks().saturating_mul(512))
        .unwrap_or(0)
        .min(size);
    let need = size.saturating_sub(allocated);
    const RESERVE: u64 = 4 * 1024 * 1024;
    if avail < need.saturating_add(RESERVE) {
        let need_mb = (need + RESERVE) as f64 / (1024.0 * 1024.0);
        let avail_mb = avail as f64 / (1024.0 * 1024.0);
        return Err(format!(
            "磁盘空间不足：需要约 {:.1} MB，可用 {:.1} MB，请清理空间后重试",
            need_mb, avail_mb
        ));
    }
    Ok(())
}

pub fn add(args: Value) -> Result<Value, String> {
    let url = args["url"]
        .as_str()
        .ok_or("缺少下载地址")?
        .trim()
        .to_string();
    let parsed = parse_url(&url)?;
    if parsed.host.is_empty() {
        return Err("下载地址缺少主机".into());
    }
    let dir = args["dir"].as_str().ok_or("缺少保存目录")?.to_string();
    let mut name = args["name"]
        .as_str()
        .map(sanitize)
        .unwrap_or_else(|| name_from_url(&url));
    // 流式清单本身不是可播放文件：默认落盘为 .ts / .mp4，并替换掉清单扩展名。
    if is_hls_url(&url) {
        let lower = name.to_lowercase();
        if lower.ends_with(".m3u8") {
            name = format!("{}.ts", &name[..name.len() - 5]);
        } else if !lower.ends_with(".ts") && !name.contains('.') {
            name.push_str(".ts");
        }
    } else if is_dash_url(&url) {
        let lower = name.to_lowercase();
        if lower.ends_with(".mpd") {
            name = format!("{}.mp4", &name[..name.len() - 4]);
        } else if !lower.ends_with(".mp4") && !name.contains('.') {
            name.push_str(".mp4");
        }
    }
    let connections = args["connections"].as_u64().unwrap_or(8).clamp(1, 32) as usize;
    let mut mirrors: Vec<String> = args["mirrors"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && s != &url && parse_url(s).is_ok())
                .collect()
        })
        .unwrap_or_default();
    mirrors.truncate(8);
    let headers: Vec<(String, String)> = args["headers"]
        .as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .filter(|(k, v)| {
                    !k.is_empty()
                        && !v.is_empty()
                        && !k.bytes().any(|b| b == b'\r' || b == b'\n')
                        && !v.bytes().any(|b| b == b'\r' || b == b'\n')
                })
                .collect()
        })
        .unwrap_or_default();
    let retries = args["retries"].as_u64().unwrap_or(2).clamp(0, 10) as u32;
    let resume = args["resume"].as_bool().unwrap_or(false);
    let block_kb = args["block_kb"].as_u64().unwrap_or(512).clamp(0, 8192) as u32;
    let (bind_ip, bind_if) = parse_bind(args["bind"].as_str().unwrap_or(""));
    let ip_mode = args["ip_mode"].as_str().unwrap_or("auto").to_string();
    let dns_mode = args["dns_mode"].as_str().unwrap_or("all").to_string();
    let dns_servers: Vec<String> = args["dns_servers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_else(|| vec!["223.5.5.5".into(), "119.29.29.29".into()]);
    let dir_path = PathBuf::from(&dir);
    fs::create_dir_all(&dir_path).map_err(|e| format!("无法创建目录: {}", e))?;

    if !resume {
        name = unique_final_name(&dir_path, &name);
    }
    let hash = url_hash(&url, &name);
    let data_path = dir_path.join(format!(".{}.{}.pmdown", name, hash));
    let meta_path = dir_path.join(format!(".{}.{}.pmdown.json", name, hash));
    let final_path = dir_path.join(&name);
    let target_key = final_path.to_string_lossy().to_string();
    reserve_target(&target_key)?;

    let (task_id, task) = new_task("download");
    let id = task_id.clone();
    let state = Arc::new(DlState {
        url: url.clone(),
        mirrors: mirrors.clone(),
        headers: headers.clone(),
        dns: dns_servers.clone(),
        connections,
        block_kb,
        retries,
        name: Mutex::new(name.clone()),
        dir: dir.clone(),
        kind: Mutex::new("http".into()),
        parts_total: AtomicU64::new(0),
        parts_done: AtomicU64::new(0),
        size: AtomicU64::new(0),
        done: AtomicU64::new(0),
        speed_kbps: AtomicU64::new(0),
        status: Mutex::new("probing".into()),
        error: Mutex::new(None),
        data_path: Mutex::new(data_path),
        meta_path: Mutex::new(meta_path),
        final_path: Mutex::new(final_path),
        chunk_bounds: Mutex::new(Vec::new()),
        chunk_done: Mutex::new(None),
        cells: Mutex::new(Vec::new()),
        resume,
        chunk_size: AtomicU64::new(0),
        cdn: Mutex::new(Vec::new()),
        workers: Mutex::new(Vec::new()),
        conn_cap: AtomicUsize::new(connections),
        etag: Mutex::new(None),
        last_modified: Mutex::new(None),
        target_key: target_key.clone(),
        delete_on_exit: AtomicBool::new(false),
        stop_requested: AtomicBool::new(false),
    });
    dls().lock().unwrap().insert(id.clone(), state.clone());

    let st = state.clone();
    spawn_task(task, move |tk| {
        run(
            st,
            tk,
            connections,
            dns_servers,
            mirrors,
            headers,
            retries,
            block_kb,
            bind_ip,
            bind_if,
            ip_mode,
            dns_mode,
        )
    });
    Ok(json!({"task_id": task_id, "id": id, "name": name}))
}

/// 探测类请求的轻量重试：移动网络切换或空闲连接被中断时避免整任务直接失败。
fn send_with_retry(
    req: &Req,
    cache: &ResolveCache,
    attempts: u32,
) -> Result<crate::http::Response, String> {
    let attempts = attempts.max(1);
    let mut last = String::new();
    for i in 0..attempts {
        match send(req, cache) {
            Ok(r) => return Ok(r),
            Err(e) => {
                let kind = netfail::classify(&e);
                last = e;
                if i + 1 < attempts && kind.retriable_same_path() {
                    let wait = netfail::backoff_ms(kind, i, 0).clamp(120, 1200);
                    thread::sleep(Duration::from_millis(wait));
                } else if i + 1 < attempts {
                    break;
                }
            }
        }
    }
    Err(last)
}

fn build_req(method: &str, url: &str, headers: &[(String, String)]) -> Req {
    let mut r = Req::new(method, url);
    for (k, v) in headers {
        r.headers.push((k.clone(), v.clone()));
    }
    r
}

fn build_cdn_pool(
    urls: &[String],
    servers: &[String],
    ip_mode: &str,
    dns_mode: &str,
) -> Vec<CdnEntry> {
    let mut out: Vec<CdnEntry> = Vec::new();
    let mut servers = dns::dedupe_servers(servers);
    if dns_mode == "primary" && servers.len() > 1 {
        servers.truncate(1);
    }
    let qtypes: &[u16] = match ip_mode {
        "v4" => &[1],
        "v6" => &[28],
        _ => &[1, 28],
    };
    for url in urls {
        let host = match parse_url(url) {
            Ok(p) => p.host,
            Err(_) => continue,
        };
        let mut got = false;
        // 按设置选择 A/AAAA 与 DNS 数量；每条记录保留命中的 DNS 与耗时。
        for &qtype in qtypes {
            for a in dns::query_all(&host, &servers, qtype, Duration::from_secs(3)) {
                if a.ips.is_empty() {
                    continue;
                }
                got = true;
                let dns_idx = dns::index_of(&servers, &a.server);
                for ip in a.ips {
                    let ip = ip.to_string();
                    // 按 (URL, IP, DNS) 去重：两台 DNS 常常解析到同一个 CDN IP，
                    // 这里保留各自的归属，线程才能真的按 DNS 分组调度。
                    if !out
                        .iter()
                        .any(|e| e.url == *url && e.ip == ip && e.dns_idx == dns_idx)
                    {
                        out.push(CdnEntry {
                            url: url.clone(),
                            ip,
                            dns: a.server.clone(),
                            ms: a.elapsed_ms,
                            dns_idx,
                        });
                    }
                }
            }
        }
        if !got {
            out.push(CdnEntry {
                url: url.clone(),
                ip: String::new(),
                dns: "自动".into(),
                ms: 0,
                dns_idx: usize::MAX,
            });
        }
    }
    out
}

/// 单个 CDN 节点的健康状态：连续失败后进入短暂冷却，成功一次立即恢复。
#[derive(Clone, Default)]
struct NodeHealthState {
    fails: u32,
    cooldown_until: Option<Instant>,
}

type NodeHealth = Arc<Mutex<Vec<NodeHealthState>>>;

fn new_node_health(pool: &[CdnEntry]) -> NodeHealth {
    Arc::new(Mutex::new(vec![NodeHealthState::default(); pool.len()]))
}

fn health_mark_ok(health: &NodeHealth, idx: usize) {
    if let Some(h) = health.lock().unwrap().get_mut(idx) {
        h.fails = 0;
        h.cooldown_until = None;
    }
}

fn health_mark_fail(health: &NodeHealth, idx: usize, kind: FailureKind) {
    if let Some(h) = health.lock().unwrap().get_mut(idx) {
        h.fails = h.fails.saturating_add(1);
        let ms = netfail::node_cooldown_ms(kind, h.fails);
        if ms > 0 {
            h.cooldown_until = Some(Instant::now() + Duration::from_millis(ms));
        }
    }
}

/// 健康感知的节点选择：按 `pool_pick` 的顺序扫描，跳过冷却中的坏节点；
/// 若所有节点都在冷却（例如整机断网），仍回退到原顺序轮换以免卡死。
fn pool_pick_healthy(
    pool: &[CdnEntry],
    health: &NodeHealth,
    pref: Option<usize>,
    rank: usize,
    attempt: usize,
) -> usize {
    let now = Instant::now();
    let guard = health.lock().unwrap();
    for extra in 0..pool.len() {
        let cand = pool_pick(pool, pref, rank, attempt.saturating_add(extra));
        let cooling = guard
            .get(cand)
            .map(|h| h.cooldown_until.is_some_and(|until| until > now))
            .unwrap_or(false);
        if !cooling {
            return cand;
        }
    }
    // 全部冷却：优先选冷却最早结束的节点，避免无意义的随机撞坏节点。
    let best =
        (0..pool.len()).min_by_key(|&i| guard.get(i).and_then(|h| h.cooldown_until).unwrap_or(now));
    best.unwrap_or_else(|| pool_pick(pool, pref, rank, attempt))
}

/// 选出本线程第 `attempt` 次尝试该用的节点。
///
/// 线程 i 的首选 DNS 是 `i % n`；`rank` 是「同一台 DNS 下的第几条线程」，
/// 用它做组内起点，避免同组线程全盯住同一个 IP。前 `own.len()` 次尝试只在
/// 首选 DNS 的节点里换，之后才滑到其它 DNS 的节点，最后还有解析失败项兜底。
fn pool_pick(pool: &[CdnEntry], pref: Option<usize>, rank: usize, attempt: usize) -> usize {
    let n = pool.len();
    if n == 0 {
        return 0;
    }
    let Some(p) = pref else {
        return (rank + attempt) % n;
    };
    let own: Vec<usize> = (0..n).filter(|&i| pool[i].dns_idx == p).collect();
    if !own.is_empty() {
        if attempt < own.len() {
            return own[(rank + attempt) % own.len()];
        }
        // 首选 DNS 的节点都试过一轮：如果整池只有这一台 DNS，就继续在组内轮换。
        let rest: Vec<usize> = (0..n).filter(|&i| pool[i].dns_idx != p).collect();
        if !rest.is_empty() {
            return rest[(rank + attempt) % rest.len()];
        }
        return own[(rank + attempt) % own.len()];
    }
    let rest: Vec<usize> = (0..n).filter(|&i| pool[i].dns_idx != p).collect();
    rest[(rank + attempt) % rest.len().max(1)]
}

#[allow(clippy::too_many_arguments)]
fn run(
    state: Arc<DlState>,
    task: Arc<Task>,
    connections: usize,
    dns_servers: Vec<String>,
    mirrors: Vec<String>,
    headers: Vec<(String, String)>,
    retries: u32,
    block_kb: u32,
    bind_ip: Option<IpAddr>,
    bind_if: String,
    ip_mode: String,
    dns_mode: String,
) {
    let _lease = TargetLease::take(&state.target_key);
    let _cleanup = DlCleanup {
        state: state.clone(),
        data: state.data_path.lock().unwrap().clone(),
        meta: state.meta_path.lock().unwrap().clone(),
    };
    // 排队等待空位：上限可随时由设置页调整，阻塞中的任务重新读取后即可启动。
    loop {
        if task.cancel.load(Ordering::Relaxed) {
            let st = cancel_status(state.stop_requested.load(Ordering::Relaxed));
            *state.status.lock().unwrap() = st.into();
            task.finish(st, json!({"reason": "排队时取消"}));
            return;
        }
        let cur = DL_ACTIVE.load(Ordering::Relaxed);
        if cur < max_active()
            && DL_ACTIVE
                .compare_exchange(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            break;
        }
        {
            let mut st = state.status.lock().unwrap();
            if st.as_str() == "probing" {
                *st = "queued".into();
                task.emit(json!({"type": "state", "status": "queued"}));
            }
        }
        thread::sleep(Duration::from_millis(200));
    }
    {
        let mut st = state.status.lock().unwrap();
        if st.as_str() == "queued" {
            *st = "probing".into();
            task.emit(json!({"type": "state", "status": "probing"}));
        }
    }
    let _run_guard = DlRunGuard;
    let cache = Arc::new(
        ResolveCache::new(dns_servers, Duration::from_secs(8)).with_modes(&dns_mode, &ip_mode),
    );
    let data_path = state.data_path.lock().unwrap().clone();
    let meta_path = state.meta_path.lock().unwrap().clone();
    let final_path = state.final_path.lock().unwrap().clone();
    // 本地分块已完整时直接收尾（重试「100% 但保存失败」无需再联网探测）。
    if let Some((size, saved)) = try_finalize_local(&state, &data_path, &meta_path, &final_path) {
        update_saved_location(&state, &saved);
        state.size.store(size, Ordering::Relaxed);
        state.done.store(size, Ordering::Relaxed);
        *state.status.lock().unwrap() = "done".into();
        task.emit(json!({"type": "done", "path": saved.to_string_lossy(), "size": size, "name": state_name(&state)}));
        task.finish(
            "done",
            json!({"path": saved.to_string_lossy(), "size": size, "name": state_name(&state), "resumed": true}),
        );
        return;
    }
    // 流式清单：HLS / DASH 直接解析清单、下载分片并顺序拼接。
    let is_hls = is_hls_url(&state.url);
    let is_dash = is_dash_url(&state.url);
    if is_hls || is_dash {
        return run_manifest(
            state, task, cache, headers, bind_ip, bind_if, is_hls, data_path, meta_path, final_path,
        );
    }

    // 1) 探测大小与 Range 支持
    let mut size = 0u64;
    let mut supports_range = false;
    let mut head_err = String::new();
    let all_urls: Vec<String> = std::iter::once(state.url.clone())
        .chain(mirrors.iter().cloned())
        .collect();
    let mut probe_url = state.url.clone();
    for u in &all_urls {
        let mut head = build_req("HEAD", u, &headers);
        head.bind_ip = bind_ip;
        head.bind_if = bind_if.clone();
        match send_with_retry(&head, &cache, 3) {
            Ok(r) => {
                if r.status == 200 {
                    probe_url = u.clone();
                }
                if r.status == 200 {
                    size = r
                        .header("content-length")
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                    supports_range = r
                        .header("accept-ranges")
                        .map(|v| v.to_ascii_lowercase().contains("bytes"))
                        .unwrap_or(false);
                    if let Some(v) = r.header("etag") {
                        *state.etag.lock().unwrap() = Some(v.to_string());
                    }
                    if let Some(v) = r.header("last-modified") {
                        *state.last_modified.lock().unwrap() = Some(v.to_string());
                    }
                    break;
                } else {
                    head_err = format!("HEAD HTTP {}", r.status);
                }
            }
            Err(e) => head_err = e,
        }
    }
    if size == 0 || !supports_range {
        let mut req = build_req("GET", &probe_url, &headers);
        req.bind_ip = bind_ip;
        req.bind_if = bind_if.clone();
        req.headers.push(("Range".into(), "bytes=0-0".into()));
        match send_with_retry(&req, &cache, 3) {
            Ok(r) => {
                if r.status == 206 {
                    supports_range = true;
                    size = r
                        .header("content-range")
                        .and_then(parse_content_range)
                        .unwrap_or(0);
                } else if r.status == 200 {
                    size = r
                        .header("content-length")
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                }
                if let Some(v) = r.header("etag") {
                    *state.etag.lock().unwrap() = Some(v.to_string());
                }
                if let Some(v) = r.header("last-modified") {
                    *state.last_modified.lock().unwrap() = Some(v.to_string());
                }
            }
            Err(e) => {
                if task.is_cancelled() {
                    finish_cancelled(&state, &task, json!({"reason": "探测阶段取消"}));
                    return;
                }
                *state.error.lock().unwrap() = Some(format!("{} / {}", head_err, e));
                *state.status.lock().unwrap() = "error".into();
                task.emit(json!({"type": "error", "message": e}));
                task.finish("error", json!({"error": e}));
                return;
            }
        }
    }
    if size == 0 && task.is_cancelled() {
        finish_cancelled(&state, &task, json!({"reason": "探测阶段取消"}));
        return;
    }
    if size == 0 {
        let msg = "服务器未返回文件大小，无法分段下载".to_string();
        *state.error.lock().unwrap() = Some(msg.clone());
        *state.status.lock().unwrap() = "error".into();
        task.emit(json!({"type": "error", "message": msg}));
        task.finish("error", json!({"error": msg}));
        return;
    }
    state.size.store(size, Ordering::Relaxed);
    *state.status.lock().unwrap() = "running".into();
    task.emit(json!({
        "type": "probe", "size": size, "supports_range": supports_range,
        "name": state_name(&state), "path": final_path.to_string_lossy()
    }));

    let pool = Arc::new(build_cdn_pool(&all_urls, &state.dns, &ip_mode, &dns_mode));
    *state.cdn.lock().unwrap() = (*pool).clone();
    let health = new_node_health(&pool);
    let fatal_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    // 参与分流的 DNS 列表：线程 i 固定首选第 i % n 台，避免所有连接挤在同一台 DNS 上。
    // 用下标列表而不是数量，某台 DNS 完全失败时也不会让分组错位。
    let dns_used: Arc<Vec<usize>> = Arc::new({
        let mut idxs: Vec<usize> = pool
            .iter()
            .filter(|e| e.dns_idx != usize::MAX)
            .map(|e| e.dns_idx)
            .collect();
        idxs.sort_unstable();
        idxs.dedup();
        idxs
    });
    let dns_total = dns_used.len();
    task.emit(json!({
        "type": "cdn",
        "dns_total": dns_total,
        "entries": pool.iter().map(|e| json!({
            "url": e.url, "ip": e.ip, "dns": e.dns, "ms": e.ms,
            "dns_idx": if e.dns_idx == usize::MAX { Value::Null } else { json!(e.dns_idx) }
        })).collect::<Vec<_>>()
    }));

    // 2) 分段（默认 512KB：8 线程下每任务约 4MB 在途，断开重传代价小且请求数适中）
    let target_chunks = (connections * 6).max(1) as u64;
    let auto_chunk = size.div_ceil(target_chunks).max(1 << 20);
    let mut chunk_size = if block_kb > 0 {
        (block_kb as u64 * 1024).max(64 * 1024).min(size.max(1))
    } else {
        auto_chunk
    };
    // 分块过多会让进度事件、元数据和详情聚合都变得昂贵；上限 4096 段。
    if chunk_size > 0 && size / chunk_size > 4096 {
        chunk_size = size.div_ceil(4096);
    }
    let mut chunks: Vec<(u64, u64, u64)> = Vec::new(); // start, end, done
    if supports_range {
        let mut pos = 0u64;
        while pos < size {
            let end = (pos + chunk_size - 1).min(size - 1);
            chunks.push((pos, end, 0));
            pos = end + 1;
        }
    } else {
        chunks.push((0, size - 1, 0));
    }
    let connections = if supports_range { connections } else { 1 };
    // 断点续传：只有用户显式 resume，且 URL/大小/校验信息一致时才复用旧分块边界。
    // resume=false 的“重新下载”必须完全忽略旧进度，避免把旧 done 套到新布局上。
    if state.resume {
        if let Ok(text) = fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<Value>(&text) {
                let same_url = meta["url"].as_str() == Some(state.url.as_str());
                let same_size = meta["size"].as_u64() == Some(size);
                let etag_ok = match (meta["etag"].as_str(), state.etag.lock().unwrap().as_deref()) {
                    (Some(old), Some(new)) => old == new,
                    _ => true,
                };
                if same_url && same_size && etag_ok {
                    if let Some(arr) = meta["chunks"].as_array() {
                        let mut restored: Vec<(u64, u64, u64)> = arr
                            .iter()
                            .filter_map(|c| {
                                let s = c["start"].as_u64()?;
                                let e = c["end"].as_u64()?;
                                let d = c["done"].as_u64().unwrap_or(0);
                                if e < s || e >= size {
                                    return None;
                                }
                                Some((s, e, d.min(e - s + 1)))
                            })
                            .collect();
                        restored.sort_by_key(|c| c.0);
                        let bounds: Vec<(u64, u64)> = restored.iter().map(|c| (c.0, c.1)).collect();
                        if validate_coverage(&bounds, size).is_ok() {
                            chunks = restored;
                        }
                    }
                }
            }
        }
    }
    let initial_done_guess: u64 = chunks.iter().map(|c| c.2).sum();
    // 落盘前检查可用空间：空间不足时直接给出明确错误，而不是写到一半 ENOSPC。
    if let Err(msg) = ensure_disk_space(Path::new(&state.dir), &data_path, size) {
        *state.error.lock().unwrap() = Some(msg.clone());
        *state.status.lock().unwrap() = "error".into();
        task.emit(json!({"type": "error", "message": msg}));
        task.finish(
            "error",
            json!({"error": msg, "done": initial_done_guess, "size": size}),
        );
        return;
    }
    let file = match OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&data_path)
    {
        Ok(f) => {
            let existing = f.metadata().map(|m| m.len()).unwrap_or(0);
            let high_water = chunks
                .iter()
                .map(|(s, _, d)| s.saturating_add(*d))
                .max()
                .unwrap_or(0);
            // 临时文件被清理/截断时，旧的 done 计数不可信：全部重下。
            if high_water > existing {
                for c in chunks.iter_mut() {
                    c.2 = 0;
                }
            }
            if existing != size {
                let _ = f.set_len(size);
            }
            Arc::new(f)
        }
        Err(e) => {
            let msg = format!("创建文件失败: {}", e);
            *state.error.lock().unwrap() = Some(msg.clone());
            *state.status.lock().unwrap() = "error".into();
            task.emit(json!({"type": "error", "message": msg}));
            task.finish("error", json!({"error": msg}));
            return;
        }
    };

    let initial_done: u64 = chunks.iter().map(|c| c.2).sum();
    state.done.store(initial_done, Ordering::Relaxed);
    let chunk_done: Arc<Mutex<Vec<Arc<AtomicU64>>>> = Arc::new(Mutex::new(
        chunks
            .iter()
            .map(|c| Arc::new(AtomicU64::new(c.2)))
            .collect::<Vec<_>>(),
    ));
    *state.chunk_bounds.lock().unwrap() = chunks.iter().map(|c| (c.0, c.1)).collect();
    *state.chunk_done.lock().unwrap() = Some(chunk_done.clone());
    state.chunk_size.store(chunk_size, Ordering::Relaxed);
    let queue = Arc::new(AtomicUsize::new(0));
    // 失败分块重试队列：优先把尚未认领的新段发完，队列耗尽后再回收失败段。
    let retry_queue: Arc<Mutex<VecDeque<usize>>> = Arc::new(Mutex::new(VecDeque::new()));
    let retry_attempts: Arc<Mutex<HashMap<usize, u32>>> = Arc::new(Mutex::new(HashMap::new()));
    let cancel = task.cancel.clone();
    let chunks_meta: Arc<Mutex<Vec<(u64, u64)>>> =
        Arc::new(Mutex::new(chunks.iter().map(|c| (c.0, c.1)).collect()));
    // 每个分段的上界可以在运行时下调，用于把慢段对半拆开交给空闲连接。
    let limits: Arc<Mutex<Vec<Arc<AtomicU64>>>> = Arc::new(Mutex::new(
        chunks
            .iter()
            .map(|c| Arc::new(AtomicU64::new(c.1)))
            .collect(),
    ));

    let headers = Arc::new(headers.clone());
    let bind_if = Arc::new(bind_if);
    let expected_etag = state.etag.lock().unwrap().clone();
    let expected_lm = state.last_modified.lock().unwrap().clone();
    let primary_url = state.url.clone();
    let wstats: Vec<Arc<WorkerStat>> = (0..connections)
        .map(|w| Arc::new(WorkerStat::new(w)))
        .collect();
    *state.workers.lock().unwrap() = wstats.clone();
    // 连接数按需爬升：先 4 条（与浏览器单主机并发同量级），
    // 每 2 秒根据总吞吐增益决定是否加倍，无收益则冻结在当前规模。
    let ramp = Arc::new(AtomicUsize::new(connections.clamp(1, 4)));
    // 分段拆分与工作线程落盘互斥：避免拆分瞬间旧线程把数据写过新边界。
    let split_guard = Arc::new(Mutex::new(()));
    let mut handles = Vec::new();
    for (w, stat) in wstats.iter().enumerate().take(connections) {
        let state = state.clone();
        let cache = cache.clone();
        let file = file.clone();
        let queue = queue.clone();
        let retry_queue = retry_queue.clone();
        let retry_attempts = retry_attempts.clone();
        let chunk_done = chunk_done.clone();
        let chunks_meta = chunks_meta.clone();
        let limits = limits.clone();
        let cancel = cancel.clone();
        let task = task.clone();
        let headers = headers.clone();
        let pool = pool.clone();
        let stat = stat.clone();
        let bind_if = bind_if.clone();
        let ramp = ramp.clone();
        let dns_used = dns_used.clone();
        let split_guard = split_guard.clone();
        let health = health.clone();
        let fatal_error = fatal_error.clone();
        let expected_etag = expected_etag.clone();
        let expected_lm = expected_lm.clone();
        let primary_url = primary_url.clone();
        let mut chunk_buf = vec![0u8; 256 * 1024];
        handles.push(thread::spawn(move || loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            while w >= ramp.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(150));
            }
            // 先认领新段；新段发完后再回收失败段，避免坏段垄断所有连接。
            let fresh = {
                let meta = chunks_meta.lock().unwrap();
                let q = queue.load(Ordering::Relaxed);
                if q >= meta.len() {
                    None
                } else {
                    queue.fetch_add(1, Ordering::Relaxed);
                    Some(q)
                }
            };
            let idx = fresh.or_else(|| retry_queue.lock().unwrap().pop_front());
            let Some(idx) = idx else {
                if cancel.load(Ordering::Relaxed)
                    || state.done.load(Ordering::Relaxed) >= state.size.load(Ordering::Relaxed)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(120));
                continue;
            };
            let (start, end, cd, limit) = {
                let meta = chunks_meta.lock().unwrap();
                let (s, e) = meta[idx];
                let cd = chunk_done
                    .lock()
                    .unwrap()
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(AtomicU64::new(0)));
                let lm = limits
                    .lock()
                    .unwrap()
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(AtomicU64::new(e)));
                (s, e, cd, lm)
            };
            let total = end - start + 1;
            if cd.load(Ordering::Relaxed) >= total {
                continue;
            }
            *stat.state.lock().unwrap() = "下载中".into();
            // 只记第一次，后续分段接续不改写，平均速度才不会被工作线程复用摊薄。
            if stat.started_ms.load(Ordering::Relaxed) == 0 {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                stat.started_ms.store(now, Ordering::Relaxed);
            }
            let mut extra = 0u32;
            let result = loop {
                let r = download_chunk(
                    &pool,
                    w,
                    &dns_used,
                    &cache,
                    &headers,
                    retries,
                    start,
                    end,
                    &file,
                    &cd,
                    limit.as_ref(),
                    &cancel,
                    supports_range,
                    &stat,
                    bind_ip,
                    bind_if.as_str(),
                    &state.conn_cap,
                    &health,
                    &primary_url,
                    expected_etag.as_deref(),
                    expected_lm.as_deref(),
                    size,
                    &mut chunk_buf,
                    &split_guard,
                );
                match r {
                    Err(e)
                        if extra < 4
                            && !netfail::is_fatal(&e)
                            && !cancel.load(Ordering::Relaxed) =>
                    {
                        extra += 1;
                        stat.errs.fetch_add(1, Ordering::Relaxed);
                        let kind = netfail::classify(&e);
                        *stat.last_error.lock().unwrap() = e;
                        // 按失败类别退避：移动网络切换/限流恢复需要不同等待时间。
                        let wait = netfail::backoff_ms(kind, extra, w as u64).clamp(200, 2500);
                        thread::sleep(Duration::from_millis(wait));
                    }
                    other => break other,
                }
            };
            match result {
                Ok(_) => {
                    stat.chunks.fetch_add(1, Ordering::Relaxed);
                    *stat.state.lock().unwrap() = "待命".into();
                }
                Err(e) => {
                    *stat.state.lock().unwrap() = "失败".into();
                    stat.errs.fetch_add(1, Ordering::Relaxed);
                    *stat.last_error.lock().unwrap() = e.clone();
                    task.emit(json!({"type": "chunk_error", "index": idx, "message": e.clone()}));
                    if netfail::is_fatal(&e) {
                        // 磁盘写满、权限错误、源文件变化：立即终止整个任务并保留临时文件。
                        if let Ok(mut f) = fatal_error.lock() {
                            if f.is_none() {
                                *f = Some(e);
                            }
                        }
                        cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                    let kind = netfail::classify(&e);
                    let attempt = {
                        let mut a = retry_attempts.lock().unwrap();
                        let n = a.entry(idx).or_insert(0);
                        *n += 1;
                        *n
                    };
                    if attempt < 12 {
                        retry_queue.lock().unwrap().push_back(idx);
                        let wait = netfail::backoff_ms(kind, attempt, w as u64).clamp(250, 3000);
                        thread::sleep(Duration::from_millis(wait));
                    }
                }
            }
        }));
    }

    // 3) 采样、自适应调度与元数据落盘
    let start = Instant::now();
    let mut last = Instant::now();
    let mut last_done = initial_done;
    let mut watch_done = initial_done;
    let mut last_progress = Instant::now();
    let mut finished = false;
    let mut prev_done: Vec<u64> = chunk_done
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.load(Ordering::Relaxed))
        .collect();
    let mut stall_since: Vec<Instant> = vec![Instant::now(); prev_done.len()];
    // 每个分段的 EWMA 速率（字节/秒）；0 表示尚无样本或已停滞。
    let mut chunk_rates: Vec<f64> = vec![0.0; prev_done.len()];
    let mut split_count = 0usize;
    let mut last_meta_save = Instant::now();
    // 连接爬坡状态：每 2 秒比较一次总吞吐增益，有收益才加倍。
    let mut ramp_now = ramp.load(Ordering::Relaxed);
    let mut ramp_prev_bps = 0.0f64;
    let mut ramp_win_bytes = initial_done;
    let mut ramp_win_at = Instant::now();
    let ramp_window = Duration::from_secs(2);
    loop {
        thread::sleep(Duration::from_millis(500));
        let cap_now = state.conn_cap.load(Ordering::Relaxed).max(1);
        if ramp_now > cap_now {
            ramp_now = cap_now;
            ramp.store(ramp_now, Ordering::Relaxed);
        }
        // 进度由各分段的 cursor 统一汇总，worker 不再累加全局计数器；
        // 这样重试、分段拆分都不会重复计数。
        let done = {
            let meta = chunks_meta.lock().unwrap();
            let dv = chunk_done.lock().unwrap();
            let mut total = 0u64;
            for (i, (s, e)) in meta.iter().enumerate() {
                let d = dv
                    .get(i)
                    .map(|c| c.load(Ordering::Relaxed))
                    .unwrap_or(0)
                    .min(e.saturating_sub(*s) + 1);
                total = total.saturating_add(d);
            }
            total.min(size)
        };
        state.done.store(done, Ordering::Relaxed);
        if done > watch_done {
            watch_done = done;
            last_progress = Instant::now();
        }
        // 长时间零进展：不再让任务停在“0 Mbps”假死，转为可续传的失败状态。
        if done < size
            && last_progress.elapsed() > Duration::from_secs(45)
            && !cancel.load(Ordering::Relaxed)
        {
            let msg = "连续 45 秒无进展，已停止；已下载分块保留，可点击继续断点续传".to_string();
            *state.error.lock().unwrap() = Some(msg.clone());
            *state.status.lock().unwrap() = "error".into();
            state.speed_kbps.store(0, Ordering::Relaxed);
            cancel.store(true, Ordering::Relaxed);
            for h in handles {
                let _ = h.join();
            }
            let meta_now = chunks_meta.lock().unwrap().clone();
            let done_now = chunk_done.lock().unwrap();
            let _ = save_meta(&meta_path, &state, size, &done_now, &meta_now);
            task.emit(json!({"type": "error", "message": msg}));
            task.finish("error", json!({"error": msg, "done": done, "size": size}));
            return;
        }
        let dt = last.elapsed().as_secs_f64().max(0.001);
        let window_bps = done.saturating_sub(last_done) as f64 / dt;
        let mbps = window_bps * 8.0 / 1_000_000.0;
        state
            .speed_kbps
            .store((mbps * 100.0) as u64, Ordering::Relaxed);
        // 每个 Worker 的瞬时速率：按同一 500ms 窗口的字节增量计算。
        for w in wstats.iter() {
            let b = w.bytes.load(Ordering::Relaxed);
            let prev = w.last_bytes.swap(b, Ordering::Relaxed);
            let wmbps = ((b.saturating_sub(prev)) as f64 * 8.0 / 1_000_000.0) / dt;
            w.speed_kbps
                .store((wmbps * 100.0) as u64, Ordering::Relaxed);
        }
        // 自适应爬坡：新增连接必须带来实际吞吐增益，否则冻结并发规模，
        // 避免在服务器限速或移动网络瓶颈下继续加连接触发 403/429。
        if ramp_win_at.elapsed() >= ramp_window && !cancel.load(Ordering::Relaxed) && done < size {
            let win_secs = ramp_win_at.elapsed().as_secs_f64().max(0.001);
            let cur_bps = done.saturating_sub(ramp_win_bytes) as f64 / win_secs;
            let max_allowed = connections.min(cap_now);
            let next = dl_sched::ramp_next(ramp_now, max_allowed, ramp_prev_bps, cur_bps);
            if next != ramp_now {
                ramp_now = next;
                ramp.store(ramp_now, Ordering::Relaxed);
            }
            ramp_prev_bps = cur_bps;
            ramp_win_bytes = done;
            ramp_win_at = Instant::now();
        }

        // 运行时慢段接管（ECF + DEMS）：
        // - 按预计完成时间挑选最慢分段，而不是简单挑剩余字节最多；
        // - 按持有者与帮手速率比例切分（计入帮手建连耗时），避免固定中点；
        // - 高吞吐时抬高最小拆分阈值，减少无谓的请求/TLS 开销；低速尾部兜底 128KB。
        {
            let mut meta = chunks_meta.lock().unwrap();
            let mut done_vec = chunk_done.lock().unwrap();
            let mut limit_vec = limits.lock().unwrap();
            let _sg = split_guard.lock().unwrap();
            let scan_len = meta.len();
            let now = Instant::now();
            let claimed = queue.load(Ordering::Relaxed).min(scan_len);
            // 更新每段 EWMA 速率与停滞计时。
            for idx in 0..scan_len {
                let d = done_vec[idx].load(Ordering::Relaxed);
                if idx >= claimed {
                    // 尚未被 Worker 认领：停滞计时从认领后重新开始，避免新段一开工就被拆。
                    prev_done[idx] = d;
                    stall_since[idx] = now;
                    chunk_rates[idx] = 0.0;
                    continue;
                }
                let delta = d.saturating_sub(prev_done[idx]);
                if delta > 0 {
                    let sample = delta as f64 / dt;
                    chunk_rates[idx] = dl_sched::blend_rate(chunk_rates[idx], sample, false);
                    prev_done[idx] = d;
                    stall_since[idx] = now;
                } else {
                    chunk_rates[idx] *= 0.5;
                    if now.duration_since(stall_since[idx]) > Duration::from_millis(1200) {
                        chunk_rates[idx] = 0.0;
                    }
                }
            }
            // 帮手速率：当前活动分段里的最快连接，用于估算 ETA 与平衡切分比例。
            let active_count = (0..scan_len)
                .filter(|&idx| {
                    let (s, e) = meta[idx];
                    idx < claimed && done_vec[idx].load(Ordering::Relaxed) < e - s + 1
                })
                .count()
                .max(1);
            let mut helper_bps: Option<f64> = None;
            for idx in 0..claimed {
                let (s, e) = meta[idx];
                if done_vec[idx].load(Ordering::Relaxed) > e - s {
                    continue;
                }
                let r = chunk_rates[idx];
                if r > 0.0 && helper_bps.map(|b| r > b).unwrap_or(true) {
                    helper_bps = Some(r);
                }
            }
            if helper_bps.is_none() && window_bps > 0.0 {
                helper_bps = Some(window_bps / active_count as f64);
            }
            let split_floor = dl_sched::dynamic_min_split_bps(window_bps);
            let max_splits = connections * 2;

            // 停滞接管：某段持续 1.2s 没有前进，立即按比例把大部分剩余区间交给帮手。
            for idx in 0..scan_len {
                if split_count >= max_splits || !supports_range {
                    break;
                }
                if idx >= claimed {
                    continue;
                }
                let d = done_vec[idx].load(Ordering::Relaxed);
                let (s, e) = meta[idx];
                let total = e - s + 1;
                if d >= total {
                    continue;
                }
                let remaining = total.saturating_sub(d);
                let stalled = now.duration_since(stall_since[idx]) > Duration::from_millis(1200);
                if !stalled || remaining < dl_sched::MIN_SPLIT_PIECE * 2 {
                    continue;
                }
                let holder = if chunk_rates[idx] > 0.0 {
                    Some(chunk_rates[idx])
                } else {
                    Some(0.0)
                };
                let Some(keep) = dl_sched::balanced_keep(
                    remaining,
                    holder,
                    helper_bps,
                    dl_sched::SPLIT_SETUP_SECS,
                ) else {
                    continue;
                };
                let split_at = s + d + keep - 1;
                if split_at >= s + d && split_at < e {
                    limit_vec[idx].store(split_at, Ordering::Relaxed);
                    meta[idx] = (s, split_at);
                    meta.push((split_at + 1, e));
                    done_vec.push(Arc::new(AtomicU64::new(0)));
                    limit_vec.push(Arc::new(AtomicU64::new(e)));
                    prev_done.push(0);
                    stall_since.push(now);
                    chunk_rates.push(0.0);
                    split_count += 1;
                    task.emit(json!({
                        "type": "split", "index": idx, "at": split_at,
                        "left": [s, split_at], "right": [split_at + 1, e],
                        "reason": "slow-rescue",
                    }));
                }
            }

            // 空闲连接抢速：已有分段都被认领但仍存在可启动的空闲 Worker 时，
            // 按 ETA 选最慢分段并均衡切分，不等待它“卡住”。
            // 只统计 ramp 允许启动的 Worker，避免把尚未启用的爬坡槽位当成空闲。
            let allowed_workers = ramp.load(Ordering::Relaxed).max(1).min(wstats.len());
            let idle = wstats
                .iter()
                .take(allowed_workers)
                .filter(|w| {
                    let st = w.state.lock().unwrap();
                    *st != "下载中" && *st != "失败"
                })
                .count();
            let claimed_now = queue.load(Ordering::Relaxed).min(meta.len());
            if supports_range
                && idle > 0
                && claimed_now >= meta.len()
                && done < size
                && split_count < max_splits
            {
                let scan_now = meta.len();
                let samples: Vec<dl_sched::ChunkSample> = (0..scan_now)
                    .map(|idx| {
                        let (s, e) = meta[idx];
                        let d = done_vec[idx].load(Ordering::Relaxed);
                        let remaining = (e - s + 1).saturating_sub(d);
                        let rate = if chunk_rates[idx] > 0.5 {
                            Some(chunk_rates[idx])
                        } else {
                            None
                        };
                        dl_sched::ChunkSample {
                            remaining,
                            rate_bps: rate,
                        }
                    })
                    .collect();
                if let Some(victim) = dl_sched::choose_victim(&samples, split_floor) {
                    let (s, e) = meta[victim];
                    let d = done_vec[victim].load(Ordering::Relaxed);
                    let remaining = (e - s + 1).saturating_sub(d);
                    // 未知持有者速率时假设与最快连接相同（首次测量前的保守估计）。
                    let holder = samples[victim].rate_bps.or(helper_bps);
                    if let Some(keep) = dl_sched::balanced_keep(
                        remaining,
                        holder,
                        helper_bps,
                        dl_sched::SPLIT_SETUP_SECS,
                    ) {
                        let split_at = s + d + keep - 1;
                        if split_at >= s + d && split_at < e {
                            limit_vec[victim].store(split_at, Ordering::Relaxed);
                            meta[victim] = (s, split_at);
                            meta.push((split_at + 1, e));
                            done_vec.push(Arc::new(AtomicU64::new(0)));
                            limit_vec.push(Arc::new(AtomicU64::new(e)));
                            prev_done.push(0);
                            stall_since.push(now);
                            chunk_rates.push(0.0);
                            split_count += 1;
                            task.emit(json!({
                                "type": "split", "index": victim, "at": split_at,
                                "left": [s, split_at], "right": [split_at + 1, e],
                                "reason": "idle-rescue",
                            }));
                        }
                    }
                }
            }
            *state.chunk_bounds.lock().unwrap() = meta.clone();
        }

        let meta_snapshot = chunks_meta.lock().unwrap().clone();
        let done_snapshot = chunk_done.lock().unwrap().clone();
        let done_counts: Vec<u64> = done_snapshot
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .collect();
        // 详情页快照在 supervisor 里算一次，detail 调用只读 160 个聚合值。
        // 避免详情页轮询时反复遍历几万个 Atomic 并和下载线程抢锁。
        *state.cells.lock().unwrap() = build_display_cells(&meta_snapshot, &done_counts, 160);
        task.emit(json!({
            "type": "progress", "done": done, "size": size,
            "mbps": (mbps * 100.0).round() / 100.0,
            "elapsed_ms": start.elapsed().as_millis(),
        }));
        last = Instant::now();
        last_done = done;
        if last_meta_save.elapsed() >= Duration::from_secs(2)
            || done >= size
            || cancel.load(Ordering::Relaxed)
        {
            let _ = save_meta(&meta_path, &state, size, &done_snapshot, &meta_snapshot);
            last_meta_save = Instant::now();
        }
        if done >= size {
            finished = true;
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
    }
    cancel.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }
    let (done, bounds, all_complete) = {
        let meta = chunks_meta.lock().unwrap();
        let dv = chunk_done.lock().unwrap();
        let mut total = 0u64;
        let mut complete = true;
        for (i, (s, e)) in meta.iter().enumerate() {
            let size_i = e.saturating_sub(*s) + 1;
            let d = dv
                .get(i)
                .map(|c| c.load(Ordering::Relaxed))
                .unwrap_or(0)
                .min(size_i);
            total = total.saturating_add(d);
            if d < size_i {
                complete = false;
            }
        }
        (
            total.min(size),
            meta.iter().map(|(s, e)| (*s, *e)).collect::<Vec<_>>(),
            complete,
        )
    };
    state.done.store(done, Ordering::Relaxed);
    if let Some(raw) = fatal_error.lock().unwrap().clone() {
        let msg = if raw.contains("[fatal:changed]") {
            format!(
                "源文件已变化，当前下载已停止以防拼出损坏文件；已保留分块，请重新下载（{}）",
                raw
            )
        } else {
            raw
        };
        *state.error.lock().unwrap() = Some(msg.clone());
        *state.status.lock().unwrap() = "error".into();
        state.speed_kbps.store(0, Ordering::Relaxed);
        let dv = chunk_done.lock().unwrap();
        let _ = save_meta(&meta_path, &state, size, &dv, &bounds);
        drop(dv);
        task.emit(json!({"type": "error", "message": msg}));
        task.finish(
            "error",
            json!({"error": msg, "done": done, "size": size, "path": data_path.to_string_lossy()}),
        );
        return;
    }
    let coverage_ok = validate_coverage(&bounds, size).is_ok();
    if (finished || done >= size) && all_complete && coverage_ok {
        *state.status.lock().unwrap() = "finalizing".into();
        task.emit(json!({"type": "state", "status": "finalizing"}));
        let _ = file.sync_all();
        drop(file);
        match finalize_file(&data_path, &final_path, &meta_path) {
            Ok(saved) => {
                update_saved_location(&state, &saved);
                *state.status.lock().unwrap() = "done".into();
                task.emit(json!({"type": "done", "path": saved.to_string_lossy(), "size": size}));
                task.finish(
                    "done",
                    json!({"path": saved.to_string_lossy(), "size": size, "name": state_name(&state)}),
                );
            }
            Err(e) => {
                let msg = format!(
                    "下载已完成但保存文件失败：{}（临时文件已保留，可点击重试）",
                    e
                );
                *state.error.lock().unwrap() = Some(msg.clone());
                *state.status.lock().unwrap() = "error".into();
                task.emit(json!({"type": "error", "message": msg}));
                task.finish("error", json!({"error": msg, "done": done, "size": size}));
            }
        }
        return;
    }
    // 走到这里说明还有分块没写完，或分段覆盖校验失败：保留临时文件和元数据。
    let stopped = cancel.load(Ordering::Relaxed);
    let final_done_vec = chunk_done.lock().unwrap();
    let _ = save_meta(&meta_path, &state, size, &final_done_vec, &bounds);
    if stopped {
        finish_cancelled(
            &state,
            &task,
            json!({"done": done, "size": size, "path": data_path.to_string_lossy()}),
        );
        return;
    }
    let msg = if !all_complete || !coverage_ok {
        format!(
            "下载完整性校验失败（{}/{} 字节），已保留分块，可继续断点续传",
            done, size
        )
    } else {
        "下载未完成：连接中断".to_string()
    };
    *state.status.lock().unwrap() = "error".into();
    *state.error.lock().unwrap() = Some(msg);
    task.finish(
        "error",
        json!({"done": done, "size": size, "path": data_path.to_string_lossy()}),
    );
}

fn is_hls_url(url: &str) -> bool {
    parse_url(url)
        .map(|p| {
            p.path
                .split('?')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".m3u8")
        })
        .unwrap_or(false)
}

fn is_dash_url(url: &str) -> bool {
    parse_url(url)
        .map(|p| {
            p.path
                .split('?')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
                .ends_with(".mpd")
        })
        .unwrap_or(false)
}

#[derive(Clone)]
struct StreamPart {
    url: String,
    range: Option<(u64, u64)>,
    key: Option<(Vec<u8>, [u8; 16])>,
}

fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    if rel.starts_with("//") {
        return format!("{}:{}", base.split("://").next().unwrap_or("https"), rel);
    }
    let (scheme, rest) = base
        .split_once("://")
        .unwrap_or(("https", base.trim_start_matches("https://")));
    let authority = rest.split('/').next().unwrap_or("");
    if rel.starts_with('/') {
        return format!("{}://{}{}", scheme, authority, rel);
    }
    let dir = base.rsplit_once('/').map(|(d, _)| d).unwrap_or(base);
    format!(
        "{}/{}",
        dir.trim_end_matches('/'),
        rel.trim_start_matches('/')
    )
}

/// 单次流媒体请求（分片/清单/密钥）的最大字节数。
const PART_MAX_BYTES: u64 = 64 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
fn fetch_once(
    url: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    range: Option<(u64, u64)>,
    cred_origin: &str,
) -> Result<Vec<u8>, String> {
    let mut req = build_req("GET", url, headers);
    // 清单里的分片 / 密钥常指向第三方 CDN：跨域请求不携带用户的 Cookie / Authorization。
    let same_origin = !cred_origin.is_empty()
        && parse_url(url)
            .map(|p| p.origin() == cred_origin)
            .unwrap_or(false);
    if !same_origin {
        req.headers.retain(|(k, _)| {
            !matches!(
                k.to_ascii_lowercase().as_str(),
                "cookie" | "authorization" | "proxy-authorization"
            )
        });
    }
    req.bind_ip = bind_ip;
    req.bind_if = bind_if.to_string();
    req.read_timeout = Duration::from_secs(30);
    req.connect_timeout = Duration::from_secs(8);
    req.headers
        .push(("Accept-Encoding".into(), "identity".into()));
    if let Some((s, e)) = range {
        req.headers
            .push(("Range".into(), format!("bytes={}-{}", s, e)));
    }
    let r = send(&req, cache)?;
    if r.status != 200 && r.status != 206 {
        return Err(format!("HTTP {} ({})", r.status, url));
    }
    if let Some(len) = r
        .header("content-length")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if len > PART_MAX_BYTES {
            return Err(format!("分片超过大小上限 {} 字节", PART_MAX_BYTES));
        }
    }
    let mut out = Vec::new();
    r.reader
        .take(PART_MAX_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    if out.len() as u64 > PART_MAX_BYTES {
        return Err(format!("分片超过大小上限 {} 字节", PART_MAX_BYTES));
    }
    Ok(out)
}

/// 清单 / 密钥 / 分片请求的重试包装：按失败类型退避，4xx 与本地错误快速失败。
#[allow(clippy::too_many_arguments)]
fn fetch_bytes_attempts(
    url: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    range: Option<(u64, u64)>,
    cred_origin: &str,
    attempts: u32,
) -> Result<Vec<u8>, String> {
    let attempts = attempts.max(1);
    let mut last = String::new();
    for attempt in 0..attempts {
        match fetch_once(url, cache, headers, bind_ip, bind_if, range, cred_origin) {
            Ok(v) => return Ok(v),
            Err(e) => {
                let kind = netfail::classify(&e);
                let retriable = !netfail::is_fatal(&e) && kind.retriable_same_path();
                if attempt + 1 >= attempts || !retriable {
                    return Err(e);
                }
                let wait = netfail::backoff_ms(kind, attempt, 0).clamp(120, 1500);
                thread::sleep(Duration::from_millis(wait));
                last = e;
            }
        }
    }
    Err(last)
}

#[allow(clippy::too_many_arguments)]
fn fetch_bytes(
    url: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    range: Option<(u64, u64)>,
    cred_origin: &str,
) -> Result<Vec<u8>, String> {
    fetch_bytes_attempts(url, cache, headers, bind_ip, bind_if, range, cred_origin, 4)
}

fn fetch_text(
    url: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    cred_origin: &str,
) -> Result<String, String> {
    let b = fetch_bytes(url, cache, headers, bind_ip, bind_if, None, cred_origin)?;
    String::from_utf8(b).map_err(|_| "清单不是 UTF-8 文本".to_string())
}

fn hls_attrs(s: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut parts = Vec::new();
    for ch in s.chars() {
        match ch {
            '"' => {
                quoted = !quoted;
                cur.push(ch);
            }
            ',' if !quoted => {
                parts.push(cur.clone());
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        parts.push(cur);
    }
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            out.insert(
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    out
}

fn hex16(s: &str) -> Option<[u8; 16]> {
    let t = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if t.len() != 32 || !t.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&t[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn seq_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

#[allow(clippy::too_many_arguments)]
fn hls_parts(
    playlist: &str,
    base: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    cred_origin: &str,
    depth: u8,
) -> Result<Vec<StreamPart>, String> {
    if depth > 4 {
        return Err("HLS 主清单嵌套过深".into());
    }
    let text = fetch_text(playlist, cache, headers, bind_ip, bind_if, cred_origin)?;
    let mut lines = text
        .lines()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .peekable();
    // 主清单：选择带宽最高的子清单。
    if lines.any(|l| l.starts_with("#EXT-X-STREAM-INF")) {
        let mut best: Option<(u64, String)> = None;
        let ls: Vec<&str> = text.lines().map(|s| s.trim()).collect();
        let mut i = 0;
        while i < ls.len() {
            if ls[i].starts_with("#EXT-X-STREAM-INF") {
                let attrs = hls_attrs(ls[i].split_once(':').map(|(_, v)| v).unwrap_or(""));
                let bw = attrs
                    .get("BANDWIDTH")
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                if i + 1 < ls.len() && !ls[i + 1].starts_with('#') {
                    let u = resolve_url(playlist, ls[i + 1]);
                    if best.as_ref().map(|(b, _)| bw > *b).unwrap_or(true) {
                        best = Some((bw, u));
                    }
                }
            }
            i += 1;
        }
        let child = best.map(|(_, u)| u).ok_or("HLS 主清单没有子清单")?;
        return hls_parts(
            &child,
            &child,
            cache,
            headers,
            bind_ip,
            bind_if,
            cred_origin,
            depth + 1,
        );
    }
    let mut seq = 0u64;
    let mut key_uri: Option<String> = None;
    let mut key_bytes: Option<Vec<u8>> = None;
    let mut key_iv: Option<[u8; 16]> = None;
    let mut map_part: Option<StreamPart> = None;
    let mut pending_range: Option<(u64, u64)> = None;
    let mut last_range_end: Option<u64> = None;
    let mut parts = Vec::new();
    for line in text.lines().map(|s| s.trim()) {
        if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse::<u64>().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = hls_attrs(v);
            let method = attrs.get("METHOD").map(|s| s.as_str()).unwrap_or("NONE");
            if method == "NONE" {
                key_uri = None;
                key_bytes = None;
                key_iv = None;
            } else if method == "AES-128" {
                let uri = attrs.get("URI").cloned().ok_or("HLS AES-128 缺少 URI")?;
                let abs = resolve_url(playlist, &uri);
                key_iv = attrs.get("IV").and_then(|v| hex16(v));
                if key_bytes.is_none() || key_uri.as_deref() != Some(abs.as_str()) {
                    let k = fetch_bytes(&abs, cache, headers, bind_ip, bind_if, None, cred_origin)?;
                    if k.len() != 16 {
                        return Err(format!("HLS AES key 长度异常: {}", k.len()));
                    }
                    key_bytes = Some(k);
                    key_uri = Some(abs);
                }
            } else {
                return Err(format!("暂不支持 HLS 加密方式 {}", method));
            }
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = hls_attrs(v);
            if let Some(uri) = attrs.get("URI") {
                map_part = Some(StreamPart {
                    url: resolve_url(base, uri),
                    range: None,
                    key: key_bytes
                        .clone()
                        .map(|k| (k, key_iv.unwrap_or(seq_iv(seq)))),
                });
            }
        } else if let Some(v) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let (n, o) = v.split_once('@').unwrap_or((v, ""));
            if let Ok(n) = n.trim().parse::<u64>() {
                let offset = if o.trim().is_empty() {
                    last_range_end.map(|e| e + 1).unwrap_or(0)
                } else {
                    o.trim().parse::<u64>().unwrap_or(0)
                };
                pending_range = Some((offset, offset + n.saturating_sub(1)));
            }
        } else if !line.starts_with('#') {
            let url = resolve_url(base, line);
            let key = key_bytes
                .clone()
                .map(|k| (k, key_iv.unwrap_or(seq_iv(seq))));
            let range = pending_range.take();
            last_range_end = range.map(|(_, e)| e);
            parts.push(StreamPart { url, range, key });
            seq = seq.wrapping_add(1);
        }
    }
    if let Some(m) = map_part {
        parts.insert(0, m);
    }
    if parts.is_empty() {
        return Err("HLS 清单没有分片".into());
    }
    Ok(parts)
}

fn xml_attrs(tag: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    if let Ok(re) = regex::Regex::new(r#"([A-Za-z_:][A-Za-z0-9_:.-]*)="([^"]*)""#) {
        for c in re.captures_iter(tag) {
            out.insert(c[1].to_ascii_lowercase(), c[2].to_string());
        }
    }
    out
}

fn iso_duration_secs(s: &str) -> Option<f64> {
    let mut total = 0.0;
    let mut num = String::new();
    for ch in s.trim_start_matches("PT").chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num.push(ch);
        } else {
            let v: f64 = num.parse().ok()?;
            num.clear();
            total += match ch {
                'H' => v * 3600.0,
                'M' => v * 60.0,
                'S' => v,
                _ => 0.0,
            };
        }
    }
    if total > 0.0 {
        Some(total)
    } else {
        None
    }
}

fn number_width_re() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\$Number%0(\d+)d\$").unwrap())
}

#[allow(clippy::too_many_arguments)]
fn dash_parts(
    mpd_url: &str,
    cache: &ResolveCache,
    headers: &[(String, String)],
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    cred_origin: &str,
) -> Result<Vec<StreamPart>, String> {
    let text = fetch_text(mpd_url, cache, headers, bind_ip, bind_if, cred_origin)?;
    // 选码率最高的 Representation，并记录它在 MPD 中的位置，
    // 以便同时读取 Representation / AdaptationSet 两级继承的属性。
    let mut best: Option<(u64, usize, usize)> = None;
    if let Ok(re) = regex::Regex::new(r#"<Representation\b[^>]*>"#) {
        for m in re.find_iter(&text) {
            let attrs = xml_attrs(m.as_str());
            let bw = attrs
                .get("bandwidth")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let start = m.start();
            let end = text[m.end()..]
                .find("</Representation>")
                .map(|e| m.end() + e + "</Representation>".len())
                .unwrap_or(text.len());
            if best.as_ref().map(|(b, _, _)| bw > *b).unwrap_or(true) {
                best = Some((bw, start, end));
            }
        }
    }
    let (rep_block, adapt_block): (&str, &str) = match best {
        Some((_, s, e)) => {
            let adapt_start = text[..s].rfind("<AdaptationSet").unwrap_or(0);
            let adapt_end = text[e..]
                .find("</AdaptationSet>")
                .map(|x| e + x + "</AdaptationSet>".len())
                .unwrap_or(text.len());
            (&text[s..e], &text[adapt_start..adapt_end])
        }
        None => (&text[..], &text[..]),
    };
    let base_re = regex::Regex::new(r#"<BaseURL>(.*?)</BaseURL>"#).ok();
    let find_base = |block: &str| -> Option<String> {
        base_re
            .as_ref()
            .and_then(|re| re.captures(block).map(|c| c[1].trim().to_string()))
    };
    let base_raw = find_base(rep_block)
        .or_else(|| find_base(adapt_block))
        .or_else(|| find_base(&text));
    let base_url = base_raw
        .map(|u| resolve_url(mpd_url, &u))
        .unwrap_or_else(|| mpd_url.to_string());

    let mut parts = Vec::new();
    let find_tag = |block: &str, pattern: &str| -> Option<String> {
        regex::Regex::new(pattern).ok().and_then(|re| {
            re.captures(block)
                .map(|c| c.get(0).unwrap().as_str().to_string())
        })
    };
    // 初始化段：Representation > AdaptationSet > 整个 MPD。
    let init_tag = find_tag(rep_block, r#"<Initialization\b[^>]*>"#)
        .or_else(|| find_tag(adapt_block, r#"<Initialization\b[^>]*>"#))
        .or_else(|| find_tag(&text, r#"<Initialization\b[^>]*>"#));
    if let Some(tag) = init_tag.as_deref() {
        let attrs = xml_attrs(tag);
        if let Some(u) = attrs.get("sourceurl") {
            let range = attrs.get("range").and_then(|v| parse_byte_range(v));
            parts.push(StreamPart {
                url: resolve_url(&base_url, u),
                range,
                key: None,
            });
        }
    }
    // SegmentList：支持 mediaRange。
    let segment_urls = regex::Regex::new(r#"<SegmentURL\b[^>]*>"#).ok();
    if let Some(re) = segment_urls.as_ref() {
        for block in [rep_block, adapt_block] {
            for c in re.captures_iter(block) {
                let attrs = xml_attrs(c.get(0).map(|m| m.as_str()).unwrap_or(""));
                if let Some(u) = attrs.get("media") {
                    parts.push(StreamPart {
                        url: resolve_url(&base_url, u),
                        range: attrs.get("mediarange").and_then(|v| parse_byte_range(v)),
                        key: None,
                    });
                }
            }
            if !parts.is_empty() {
                break;
            }
        }
    }
    // SegmentTemplate：Representation > AdaptationSet > MPD。
    if parts.is_empty() {
        let template_tag = find_tag(rep_block, r#"<SegmentTemplate\b[^>]*>"#)
            .or_else(|| find_tag(adapt_block, r#"<SegmentTemplate\b[^>]*>"#))
            .or_else(|| find_tag(&text, r#"<SegmentTemplate\b[^>]*>"#));
        if let Some(tag) = template_tag {
            let attrs = xml_attrs(&tag);
            let media = attrs.get("media").cloned().unwrap_or_default();
            let init = attrs.get("initialization").cloned().unwrap_or_default();
            if media.contains("$Time$") {
                return Err("DASH $Time$ 模板暂不支持".into());
            }
            let start_number = attrs
                .get("startnumber")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(1);
            let timescale = attrs
                .get("timescale")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(1.0);
            let seg_dur = attrs
                .get("duration")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            let total_secs = regex::Regex::new(r#"mediaPresentationDuration="([^"]+)""#)
                .ok()
                .and_then(|re| re.captures(&text).map(|c| c[1].to_string()))
                .and_then(|s| iso_duration_secs(&s))
                .unwrap_or(0.0);
            let count = if seg_dur > 0.0 && total_secs > 0.0 {
                ((total_secs * timescale / seg_dur).ceil() as u64).clamp(1, 20000)
            } else {
                1
            };
            let rep_attrs = regex::Regex::new(r#"<Representation\b[^>]*>"#)
                .ok()
                .and_then(|re| {
                    re.captures(rep_block)
                        .map(|c| xml_attrs(c.get(0).unwrap().as_str()))
                })
                .unwrap_or_default();
            let rep_id = rep_attrs.get("id").cloned().unwrap_or_default();
            let bandwidth = rep_attrs.get("bandwidth").cloned().unwrap_or_default();
            if !init.is_empty() {
                parts.push(StreamPart {
                    url: resolve_url(&base_url, &init),
                    range: attrs
                        .get("initializationrange")
                        .and_then(|v| parse_byte_range(v)),
                    key: None,
                });
            }
            for n in start_number..(start_number + count) {
                let mut u = media.clone();
                u = u
                    .replace("$RepresentationID$", &rep_id)
                    .replace("$Bandwidth$", &bandwidth);
                if let Some(c) = number_width_re().captures(&u) {
                    let w: usize = c[1].parse().unwrap_or(0);
                    let formatted = format!("{:0width$}", n, width = w);
                    u = number_width_re()
                        .replace_all(&u, formatted.as_str())
                        .to_string();
                }
                u = u.replace("$Number$", &n.to_string());
                if u.contains('$') {
                    return Err("DASH 模板包含暂不支持的变量".into());
                }
                parts.push(StreamPart {
                    url: resolve_url(&base_url, &u),
                    range: None,
                    key: None,
                });
            }
        }
    }
    if parts.is_empty() {
        return Err("DASH 清单中未找到可下载分片（缺少 SegmentList/SegmentTemplate）".into());
    }
    Ok(parts)
}

fn parse_byte_range(v: &str) -> Option<(u64, u64)> {
    let (a, b) = v.trim().split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

fn decrypt_hls(mut data: Vec<u8>, key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>, String> {
    if key.len() != 16 {
        return Err("HLS key 长度不是 16 字节".into());
    }
    let cipher =
        cbc::Decryptor::<aes::Aes128>::new_from_slices(key, iv).map_err(|e| e.to_string())?;
    let plain_len = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut data)
        .map_err(|e| format!("HLS 解密失败: {:?}", e))?
        .len();
    // 原地解密后直接截断，避免整片再拷贝一次。
    data.truncate(plain_len);
    Ok(data)
}

#[allow(clippy::too_many_arguments)]
/// 乱序下载、按序写盘时暂存在内存中的已完成分片。
type PartReady = Arc<(Mutex<std::collections::HashMap<usize, Vec<u8>>>, Condvar)>;

#[allow(clippy::too_many_arguments)]
fn run_manifest(
    state: Arc<DlState>,
    task: Arc<Task>,
    cache: Arc<ResolveCache>,
    headers: Vec<(String, String)>,
    bind_ip: Option<IpAddr>,
    bind_if: String,
    hls: bool,
    data_path: PathBuf,
    meta_path: PathBuf,
    final_path: PathBuf,
) {
    *state.status.lock().unwrap() = "running".into();
    *state.kind.lock().unwrap() = if hls { "hls" } else { "dash" }.into();
    task.set_status("running");
    task.emit(json!({"type":"manifest","kind": if hls {"hls"} else {"dash"}, "url": state.url}));
    let cred_origin = parse_url(&state.url)
        .map(|p| p.origin())
        .unwrap_or_default();
    let parts = if hls {
        hls_parts(
            &state.url,
            &state.url,
            &cache,
            &headers,
            bind_ip,
            &bind_if,
            &cred_origin,
            0,
        )
    } else {
        dash_parts(
            &state.url,
            &cache,
            &headers,
            bind_ip,
            &bind_if,
            &cred_origin,
        )
    };
    let parts = match parts {
        Ok(p) => p,
        Err(e) => {
            if task.is_cancelled() {
                finish_cancelled(&state, &task, json!({"reason": "解析清单时取消"}));
                return;
            }
            *state.error.lock().unwrap() = Some(e.clone());
            *state.status.lock().unwrap() = "error".into();
            task.emit(json!({"type":"error","message":e}));
            task.finish("error", json!({"error":e}));
            return;
        }
    };
    let mut file = match OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&data_path)
    {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("创建文件失败: {}", e);
            *state.error.lock().unwrap() = Some(msg.clone());
            *state.status.lock().unwrap() = "error".into();
            task.finish("error", json!({"error":msg}));
            return;
        }
    };
    let parts = Arc::new(parts);
    let total_parts = parts.len();
    let part_attempts = (state.retries + 3).clamp(3, 8);
    state
        .parts_total
        .store(total_parts as u64, Ordering::Relaxed);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let ready: PartReady = Arc::new((Mutex::new(std::collections::HashMap::new()), Condvar::new()));
    let failed: Arc<Mutex<Option<(usize, String)>>> = Arc::new(Mutex::new(None));
    // 小并发预取：乱序下载、按序落盘，内存中最多缓存在途分片。
    let worker_count = total_parts.clamp(1, 4);
    let mut workers = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let parts = parts.clone();
        let cache = cache.clone();
        let headers = headers.clone();
        let bind_if = bind_if.clone();
        let cancel_task = task.clone();
        let next_idx = next_idx.clone();
        let ready = ready.clone();
        let failed = failed.clone();
        let cred_origin = cred_origin.clone();
        workers.push(thread::spawn(move || loop {
            if cancel_task.is_cancelled() || failed.lock().unwrap().is_some() {
                break;
            }
            let i = next_idx.fetch_add(1, Ordering::Relaxed);
            if i >= parts.len() {
                break;
            }
            let p = &parts[i];
            let r = fetch_bytes_attempts(
                &p.url,
                &cache,
                &headers,
                bind_ip,
                &bind_if,
                p.range,
                &cred_origin,
                part_attempts,
            );
            match r {
                Ok(mut bytes) => {
                    if let Some((key, iv)) = &p.key {
                        match decrypt_hls(bytes, key, iv) {
                            Ok(plain) => bytes = plain,
                            Err(e) => {
                                *failed.lock().unwrap() = Some((i, e));
                                ready.1.notify_all();
                                break;
                            }
                        }
                    }
                    ready.0.lock().unwrap().insert(i, bytes);
                    ready.1.notify_all();
                }
                Err(e) => {
                    if !cancel_task.is_cancelled() {
                        *failed.lock().unwrap() = Some((i, e));
                    }
                    ready.1.notify_all();
                    break;
                }
            }
        }));
    }
    let mut done_parts = 0usize;
    let mut total_bytes = 0u64;
    let mut written = 0usize;
    let mut err_msg: Option<String> = None;
    while written < total_parts {
        if task.is_cancelled() {
            break;
        }
        let mut guard = ready.0.lock().unwrap();
        while !guard.contains_key(&written) {
            if let Some((_, e)) = failed.lock().unwrap().as_ref() {
                err_msg = Some(e.clone());
                break;
            }
            if task.is_cancelled() {
                break;
            }
            let (g, _) = ready
                .1
                .wait_timeout(guard, Duration::from_millis(200))
                .unwrap();
            guard = g;
        }
        if err_msg.is_some() || task.is_cancelled() {
            break;
        }
        let Some(bytes) = guard.remove(&written) else {
            continue;
        };
        drop(guard);
        if let Err(e) = file.write_all(&bytes) {
            err_msg = Some(format!("写入文件失败: {}", e));
            break;
        }
        total_bytes += bytes.len() as u64;
        state.done.store(total_bytes, Ordering::Relaxed);
        done_parts += 1;
        state.parts_done.store(done_parts as u64, Ordering::Relaxed);
        task.emit(json!({
            "type":"part", "index": written, "done_parts": done_parts, "total_parts": total_parts,
            "bytes": total_bytes, "url": parts[written].url
        }));
        written += 1;
    }
    if err_msg.is_none() && !task.is_cancelled() {
        for w in workers {
            let _ = w.join();
        }
    }
    // 出错/暂停时不 join：在途请求线程自行结束，避免界面卡在收尾。
    if let Some(e) = err_msg {
        *state.error.lock().unwrap() = Some(e.clone());
        *state.status.lock().unwrap() = "error".into();
        task.emit(json!({"type":"error","message":e}));
        task.finish("error", json!({"error":e}));
        return;
    }
    let cancelled = task.is_cancelled();
    if cancelled {
        finish_cancelled(
            &state,
            &task,
            json!({"done": total_bytes, "parts": done_parts}),
        );
        return;
    }
    *state.status.lock().unwrap() = "finalizing".into();
    task.emit(json!({"type": "state", "status": "finalizing"}));
    let _ = file.sync_all();
    drop(file);
    match finalize_file(&data_path, &final_path, &meta_path) {
        Ok(saved) => {
            update_saved_location(&state, &saved);
            state.size.store(total_bytes, Ordering::Relaxed);
            state.done.store(total_bytes, Ordering::Relaxed);
            *state.status.lock().unwrap() = "done".into();
            task.emit(json!({"type":"done","path":saved.to_string_lossy(),"size":total_bytes,"parts":total_parts}));
            task.finish(
                "done",
                json!({
                    "path": saved.to_string_lossy(), "size": total_bytes,
                    "name": state_name(&state), "parts": total_parts, "kind": if hls {"hls"} else {"dash"}
                }),
            );
        }
        Err(e) => {
            let msg = format!("下载已完成但保存文件失败：{}（可点击重试）", e);
            *state.error.lock().unwrap() = Some(msg.clone());
            *state.status.lock().unwrap() = "error".into();
            task.emit(json!({"type": "error", "message": msg}));
            task.finish("error", json!({"error": msg}));
        }
    }
}

fn build_display_cells(
    bounds: &[(u64, u64)],
    done: &[u64],
    max_cells: usize,
) -> Vec<(u64, u64, u64, u64)> {
    if bounds.is_empty() {
        return Vec::new();
    }
    // 运行时分段拆分后 chunks_meta 不再按起点排序；展示前先排序。
    let mut items: Vec<(u64, u64, u64)> = bounds
        .iter()
        .enumerate()
        .map(|(i, (s, e))| {
            (
                *s,
                *e,
                done.get(i)
                    .copied()
                    .unwrap_or(0)
                    .min(e.saturating_sub(*s) + 1),
            )
        })
        .collect();
    items.sort_by_key(|(s, _, _)| *s);
    let cells = max_cells.max(1).min(items.len());
    let mut out = Vec::with_capacity(cells);
    for cell in 0..cells {
        let from = cell * items.len() / cells;
        let to = ((cell + 1) * items.len() / cells)
            .max(from + 1)
            .min(items.len());
        if from >= items.len() {
            break;
        }
        let s = items[from].0;
        let e = items[to - 1].1;
        let d: u64 = (from..to)
            .map(|i| items[i].2)
            .sum::<u64>()
            .min(e.saturating_sub(s) + 1);
        out.push((s, e, d, (to - from) as u64));
    }
    out
}

fn save_meta(
    path: &Path,
    state: &DlState,
    size: u64,
    chunk_done: &[Arc<AtomicU64>],
    chunks: &[(u64, u64)],
) -> Result<(), String> {
    let arr: Vec<Value> = chunks
        .iter()
        .enumerate()
        .map(|(i, (s, e))| {
            json!({
                "start": s, "end": e,
                "done": chunk_done
                    .get(i)
                    .map(|c| c.load(Ordering::Relaxed))
                    .unwrap_or(0)
                    .min(e - s + 1)
            })
        })
        .collect();
    // 只保存续传必需的非敏感参数；Cookie/Authorization 始终留在应用私有状态里。
    let text = json!({
        "version": 2,
        "url": state.url,
        "name": state_name(state),
        "size": size,
        "etag": state.etag.lock().unwrap().clone(),
        "last_modified": state.last_modified.lock().unwrap().clone(),
        "connections": state.connections,
        "block_kb": state.block_kb,
        "retries": state.retries,
        "mirrors": state.mirrors,
        "dns": state.dns,
        "data_file": state.data_path.lock().unwrap().to_string_lossy(),
        "chunk_size": state.chunk_size.load(Ordering::Relaxed),
        "updated": now_secs(),
        "chunks": arr,
    })
    .to_string();
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn download_chunk(
    pool: &[CdnEntry],
    worker_idx: usize,
    dns_used: &[usize],
    cache: &ResolveCache,
    headers: &[(String, String)],
    retries: u32,
    start: u64,
    end: u64,
    file: &Arc<File>,
    chunk_done: &AtomicU64,
    limit: &AtomicU64,
    cancel: &Arc<AtomicBool>,
    supports_range: bool,
    worker: &Arc<WorkerStat>,
    bind_ip: Option<IpAddr>,
    bind_if: &str,
    conn_cap: &AtomicUsize,
    health: &NodeHealth,
    primary_url: &str,
    expected_etag: Option<&str>,
    expected_lm: Option<&str>,
    total_size: u64,
    buf: &mut [u8],
    split_guard: &Mutex<()>,
) -> Result<(), String> {
    let mut last_err = String::new();
    // 非 Range 模式无法从中间续传：每次重试都从头写，进度也必须归零。
    let mut offset = if supports_range {
        chunk_done.load(Ordering::Relaxed)
    } else {
        chunk_done.store(0, Ordering::Relaxed);
        0
    };
    let effective_end = end.min(limit.load(Ordering::Relaxed));
    let expected_total = effective_end.saturating_sub(start) + 1;
    if offset >= expected_total {
        return Ok(());
    }
    // 线程的首选 DNS 固定下来：重试时先在本组内换节点，全组失败才用其它 DNS 的节点。
    let pref = if dns_used.is_empty() {
        None
    } else {
        Some(dns_used[worker_idx % dns_used.len()])
    };
    *worker.dns_pref.lock().unwrap() = pref;
    // 同一台 DNS 下的第几条线程，决定组内从哪个节点开始轮。
    let rank = worker_idx / dns_used.len().max(1);
    let seed = worker_idx as u64;
    for attempt in 0..=retries {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let pool_idx = pool_pick_healthy(pool, health, pref, rank, attempt as usize);
        let entry = &pool[pool_idx];
        let mut req = build_req("GET", &entry.url, headers);
        // 用户自定义 Range 会破坏分段调度，统一忽略。
        req.headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case("range"));
        req.bind_ip = bind_ip;
        req.bind_if = bind_if.to_string();
        req.pin_ip = entry.ip.parse().ok();
        req.pin_dns = Some(entry.dns.clone());
        // 没预解析出 IP（或该节点全部失败）时，用本线程的首选 DNS 现解析，失败自动回退。
        req.dns_pref = pref;
        if supports_range {
            req.headers.push((
                "Range".into(),
                format!("bytes={}-{}", start + offset, effective_end),
            ));
            // Range 模式可断点续传：读超时后换连接从 offset 继续，更快从僵死链路脱身。
            req.read_timeout = Duration::from_secs(8);
        }
        req.headers
            .push(("Accept-Encoding".into(), "identity".into()));
        *worker.ip.lock().unwrap() = entry.ip.clone();
        *worker.dns.lock().unwrap() = entry.dns.clone();
        *worker.cdn.lock().unwrap() = entry.url.clone();
        let mut resp = match send(&req, cache) {
            Ok(r) => r,
            Err(e) => {
                let kind = netfail::classify(&e);
                last_err = format!("{} ({})", e, entry.url);
                health_mark_fail(health, pool_idx, kind);
                if netfail::is_fatal(&last_err) {
                    return Err(last_err);
                }
                if attempt < retries && (kind.retriable_same_path() || pool.len() > 1) {
                    let wait = netfail::backoff_ms(kind, attempt, seed).min(2500);
                    if wait > 0 {
                        thread::sleep(Duration::from_millis(wait));
                    }
                }
                continue;
            }
        };
        let status_kind = match resp.status {
            401 | 407 => Some(FailureKind::Auth),
            403 => Some(FailureKind::Forbidden),
            404 | 410 => Some(FailureKind::NotFound),
            429 => Some(FailureKind::RateLimited),
            500..=599 => Some(FailureKind::Server),
            _ => None,
        };
        if let Some(kind) = status_kind {
            health_mark_fail(health, pool_idx, kind);
        }
        let retry_after = resp
            .header("retry-after")
            .and_then(netfail::parse_retry_after_ms);
        if resp.status == 403 || resp.status == 429 {
            // 服务器拒绝多连接：下调并发上限，避免继续触发风控。
            loop {
                let v = conn_cap.load(Ordering::Relaxed);
                let next = (v / 2).max(1);
                if conn_cap
                    .compare_exchange(v, next, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break;
                }
            }
        }
        if supports_range && resp.status == 206 {
            match resp.header("content-range") {
                Some(cr) => match parse_content_range_parts(cr) {
                    Some((got_start, got_end, total)) => {
                        let expected_start = start + offset;
                        if got_start != expected_start {
                            last_err = format!("Range 起点不符: {} ({})", cr, entry.url);
                            health_mark_fail(health, pool_idx, FailureKind::Interrupted);
                            if attempt < retries {
                                let wait =
                                    netfail::backoff_ms(FailureKind::Interrupted, attempt, seed)
                                        .min(2000);
                                thread::sleep(Duration::from_millis(wait));
                            }
                            continue;
                        }
                        if let Some(total) = total {
                            if total != total_size {
                                return Err(format!(
                                    "源文件已变化：长度 {}→{}，请重新下载 [fatal:changed]",
                                    total_size, total
                                ));
                            }
                            if got_end >= total {
                                last_err = format!("Content-Range 越界: {} ({})", cr, entry.url);
                                health_mark_fail(health, pool_idx, FailureKind::Interrupted);
                                if attempt < retries {
                                    let wait = netfail::backoff_ms(
                                        FailureKind::Interrupted,
                                        attempt,
                                        seed,
                                    )
                                    .min(2000);
                                    thread::sleep(Duration::from_millis(wait));
                                }
                                continue;
                            }
                        }
                    }
                    None => {
                        last_err = format!("Content-Range 无法解析: {} ({})", cr, entry.url);
                        health_mark_fail(health, pool_idx, FailureKind::Interrupted);
                        if attempt < retries {
                            let wait = netfail::backoff_ms(FailureKind::Interrupted, attempt, seed)
                                .min(2000);
                            thread::sleep(Duration::from_millis(wait));
                        }
                        continue;
                    }
                },
                None => {
                    last_err = format!("206 响应缺少 Content-Range ({})", entry.url);
                    health_mark_fail(health, pool_idx, FailureKind::Interrupted);
                    if attempt < retries {
                        let wait =
                            netfail::backoff_ms(FailureKind::Interrupted, attempt, seed).min(2000);
                        thread::sleep(Duration::from_millis(wait));
                    }
                    continue;
                }
            }
        }
        // 只在请求主站（未配置镜像）时校验文件身份；镜像站可能生成不同的 ETag。
        let check_identity = entry.url == primary_url;
        if check_identity {
            if let (Some(exp), Some(got)) = (expected_etag, resp.header("etag")) {
                if !etag_equivalent(exp, got) {
                    return Err("源文件已变化（ETag 不一致），请重新下载 [fatal:changed]".into());
                }
            }
            if let (Some(exp), Some(got)) = (expected_lm, resp.header("last-modified")) {
                if exp != got {
                    return Err(
                        "源文件已变化（Last-Modified 不一致），请重新下载 [fatal:changed]".into(),
                    );
                }
            }
        }
        if !((!supports_range && resp.status == 200) || (supports_range && resp.status == 206)) {
            last_err = format!("HTTP {} ({})", resp.status, entry.url);
            if status_kind.is_none() {
                health_mark_fail(health, pool_idx, FailureKind::Interrupted);
            }
            let kind = netfail::classify(&last_err);
            if !kind.retriable_same_path() && pool.len() <= 1 {
                return Err(last_err);
            }
            if attempt < retries {
                let mut wait = netfail::backoff_ms(kind, attempt, seed);
                if resp.status == 429 || resp.status == 503 {
                    if let Some(ra) = retry_after {
                        wait = wait.max(ra);
                    }
                }
                if wait > 0 {
                    thread::sleep(Duration::from_millis(wait.min(4000)));
                }
            }
            continue;
        }
        // 读取响应体。移动网络下连接可能被中途 abort（os error 103）：
        // Range 模式保留已写入的 offset，下一轮尝试自动换新连接并从断点续传。
        let mut body_err: Option<String> = None;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            let cap = end.min(limit.load(Ordering::Relaxed));
            let remain = cap.saturating_sub(start + offset) + 1;
            if remain == 0 || start + offset > cap {
                break;
            }
            let read_len = remain.min(buf.len() as u64) as usize;
            let n = match resp.reader.read(&mut buf[..read_len]) {
                Ok(n) => n,
                Err(e) => {
                    body_err = Some(e.to_string());
                    break;
                }
            };
            if n == 0 {
                break;
            }
            // 取消后不再写入，避免旧任务在暂停/继续切换时与新任务竞争。
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            // 与 supervisor 的拆分互斥：取上界、裁剪、落盘在锁内完成，
            // 保证拆分后的新分段区间绝不会被旧线程越界写入或重复计数。
            let allowed = {
                let _sg = split_guard.lock().unwrap();
                let cap_now = end.min(limit.load(Ordering::Relaxed));
                let allowed = (cap_now.saturating_sub(start + offset) + 1).min(n as u64) as usize;
                if allowed == 0 {
                    0
                } else {
                    let write_at = start + offset;
                    file.write_at(&buf[..allowed], write_at)
                        .map_err(|e| format!("写入文件失败: {}", e))?;
                    offset += allowed as u64;
                    chunk_done.store(offset, Ordering::Relaxed);
                    worker.bytes.fetch_add(allowed as u64, Ordering::Relaxed);
                    allowed
                }
            };
            if allowed == 0 || allowed < n {
                break;
            }
        }
        if let Some(e) = body_err {
            last_err = format!("{} ({})", e, entry.url);
            let kind = netfail::classify(&last_err);
            health_mark_fail(health, pool_idx, kind);
            if netfail::is_fatal(&last_err) || !supports_range {
                return Err(last_err);
            }
            if attempt < retries {
                let wait = netfail::backoff_ms(kind, attempt, seed).min(2500);
                if wait > 0 {
                    thread::sleep(Duration::from_millis(wait));
                }
            }
            continue;
        }
        let final_end = end.min(limit.load(Ordering::Relaxed));
        let expected = final_end.saturating_sub(start) + 1;
        if offset >= expected {
            health_mark_ok(health, pool_idx);
            return Ok(());
        }
        last_err = format!("分段未完成 {}/{} ({})", offset, expected, entry.url);
        health_mark_fail(health, pool_idx, FailureKind::Interrupted);
        if !supports_range {
            return Err(last_err);
        }
        if attempt < retries {
            let wait = netfail::backoff_ms(FailureKind::Interrupted, attempt, seed).min(2500);
            if wait > 0 {
                thread::sleep(Duration::from_millis(wait));
            }
        }
    }
    Err(last_err)
}

pub fn list() -> Value {
    let map = dls().lock().unwrap();
    let mut items = Vec::new();
    for (id, s) in map.iter() {
        items.push(json!({
            "id": id,
            "url": s.url,
            "name": s.name.lock().unwrap().clone(),
            "path": s.final_path.lock().unwrap().to_string_lossy(),
            "data_file": s.data_path.lock().unwrap().to_string_lossy(),
            "meta_file": s.meta_path.lock().unwrap().to_string_lossy(),
            "dir": s.dir,
            "size": s.size.load(Ordering::Relaxed),
            "done": s.done.load(Ordering::Relaxed),
            "mbps": (s.speed_kbps.load(Ordering::Relaxed) as f64) / 100.0,
                        "status": *s.status.lock().unwrap(),
            "error": *s.error.lock().unwrap(),
            "mirrors": s.mirrors,
            "kind": *s.kind.lock().unwrap(),
            "parts_total": s.parts_total.load(Ordering::Relaxed),
            "parts_done": s.parts_done.load(Ordering::Relaxed),
            "headers": s.headers.iter().cloned().collect::<HashMap<String, String>>(),
            "dns": s.dns,
            "connections": s.connections,
            "block_kb": s.block_kb,
            "retries": s.retries,
        }));
    }
    json!({"items": items})
}

pub fn detail(args: &Value) -> Result<Value, String> {
    let id = args["id"].as_str().ok_or("缺少 id")?;
    let state = dls().lock().unwrap().get(id).cloned().ok_or("任务不存在")?;
    let chunk_total = state.chunk_bounds.lock().unwrap().len();
    // 只读 supervisor 预聚合的 160 格，不再触碰每个分块的 Atomic 和锁。
    let cells = state.cells.lock().unwrap().clone();
    let chunks: Vec<Value> = cells
        .iter()
        .enumerate()
        .map(|(i, (s, e, d, count))| {
            let sz = e.saturating_sub(*s) + 1;
            json!({
                "index": i, "start": s, "end": e, "size": sz, "done": d,
                "count": count,
                "percent": if sz > 0 { (*d as f64 / sz as f64) * 100.0 } else { 0.0 }
            })
        })
        .collect();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let workers: Vec<Value> = state
        .workers
        .lock()
        .unwrap()
        .iter()
        .map(|w| {
            let started = w.started_ms.load(Ordering::Relaxed);
            // 已工作时长（毫秒）；未开始的行为 0，前端据此隐藏平均速度。
            let elapsed_ms = if started == 0 {
                0
            } else {
                now_ms.saturating_sub(started)
            };
            json!({
                "id": w.id,
                "ip": *w.ip.lock().unwrap(),
                "dns": *w.dns.lock().unwrap(),
                "dns_pref": *w.dns_pref.lock().unwrap(),
                "cdn": *w.cdn.lock().unwrap(),
                "bytes": w.bytes.load(Ordering::Relaxed),
                "mbps": (w.speed_kbps.load(Ordering::Relaxed) as f64) / 100.0,
                "chunks": w.chunks.load(Ordering::Relaxed),
                "state": *w.state.lock().unwrap(),
                "last_error": *w.last_error.lock().unwrap(),
                "elapsed_ms": elapsed_ms,
                "errs": w.errs.load(Ordering::Relaxed),
            })
        })
        .collect();
    let cdn_entries = state.cdn.lock().unwrap().clone();
    // 参与分流的 DNS 台数（按归属下标去重）。
    let dns_total = {
        let mut idxs: Vec<usize> = cdn_entries
            .iter()
            .filter(|e| e.dns_idx != usize::MAX)
            .map(|e| e.dns_idx)
            .collect();
        idxs.sort_unstable();
        idxs.dedup();
        idxs.len()
    };
    // 展示层按 IP 合并：同一个 IP 常被多台 DNS 解析到，
    // 界面上把命中的 DNS 并列出来即可，不必重复列出多条节点。
    let mut agg: Vec<(String, String, Vec<String>, u128)> = Vec::new();
    for e in cdn_entries.iter() {
        if let Some(slot) = agg
            .iter_mut()
            .find(|(u, i, _, _)| u == &e.url && i == &e.ip)
        {
            if !slot.2.contains(&e.dns) {
                slot.2.push(e.dns.clone());
            }
            if e.ms > 0 && (slot.3 == 0 || e.ms < slot.3) {
                slot.3 = e.ms;
            }
        } else {
            agg.push((e.url.clone(), e.ip.clone(), vec![e.dns.clone()], e.ms));
        }
    }
    let cdn: Vec<Value> = agg
        .iter()
        .map(|(u, ip, dns, ms)| json!({ "url": u, "ip": ip, "dns": dns.join(" · "), "ms": ms }))
        .collect();
    Ok(json!({
        "id": id,
        "url": state.url,
        "mirrors": state.mirrors,
        "dns_servers": state.dns,
        "name": state_name(&state),
        "path": state.final_path.lock().unwrap().to_string_lossy(),
        "data_file": state.data_path.lock().unwrap().to_string_lossy(),
        "meta_file": state.meta_path.lock().unwrap().to_string_lossy(),
        "size": state.size.load(Ordering::Relaxed),
        "done": state.done.load(Ordering::Relaxed),
        "mbps": (state.speed_kbps.load(Ordering::Relaxed) as f64) / 100.0,
        "status": *state.status.lock().unwrap(),
        "error": *state.error.lock().unwrap(),
        "chunk_size": state.chunk_size.load(Ordering::Relaxed),
        "chunk_total": chunk_total,
        "kind": *state.kind.lock().unwrap(),
        "parts_total": state.parts_total.load(Ordering::Relaxed),
        "parts_done": state.parts_done.load(Ordering::Relaxed),
        "chunks": chunks,
        "workers": workers,
        "cdn": cdn,
        "dns_total": dns_total,
        "connections": state.connections,
    }))
}

/// 扫描下载目录里的 `.name.pmdown.json`，恢复被系统杀进程后丢失的任务记录。
/// 返回的条目只用于列表展示与断点继续；实际继续时以 meta 里的分块边界为准。
pub fn scan(args: &Value) -> Value {
    let dir = args["dir"].as_str().unwrap_or("").trim();
    if dir.is_empty() {
        return json!({"items": []});
    }
    let mut items: Vec<Value> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.starts_with('.') || !fname.ends_with(".pmdown.json") {
                continue;
            }
            let stem = fname
                .trim_start_matches('.')
                .trim_end_matches(".pmdown.json")
                .to_string();
            if stem.is_empty() {
                continue;
            }
            let text = match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let meta: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let name = meta["name"]
                .as_str()
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    // 新格式为 name.<16位hash>；旧格式只有 name。
                    let mut s = stem.as_str();
                    if let Some((head, tail)) = s.rsplit_once('.') {
                        if tail.len() == 16 && tail.chars().all(|c| c.is_ascii_hexdigit()) {
                            s = head;
                        }
                    }
                    s.to_string()
                });
            let data_path = meta["data_file"]
                .as_str()
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new(dir).join(format!(".{}.pmdown", name)));
            if !data_path.is_file() {
                continue;
            }
            let url = meta["url"].as_str().unwrap_or("").to_string();
            if url.is_empty() {
                continue;
            }
            let size = meta["size"].as_u64().unwrap_or(0);
            let mut done = 0u64;
            let mut chunk_total = 0u64;
            if let Some(arr) = meta["chunks"].as_array() {
                chunk_total = arr.len() as u64;
                for c in arr {
                    let s = c["start"].as_u64().unwrap_or(0);
                    let e = c["end"].as_u64().unwrap_or(s);
                    let d = c["done"].as_u64().unwrap_or(0).min(e.saturating_sub(s) + 1);
                    done = done.saturating_add(d);
                }
            }
            if size == 0 {
                continue;
            }
            // 所有分块都已落盘，只差改名收尾（常见于最后一刻被杀进程）。
            // 这种任务已经下完，直接转成正式文件并从恢复列表移除，
            // 避免下次启动还提示「继续下载」而重下一份。
            // 正在跑的任务不能碰：它自己会在收尾时改名，这里抢跑会写坏文件。
            let busy = dls().lock().unwrap().values().any(|s| {
                let path = s.data_path.lock().unwrap().clone();
                if path != data_path {
                    return false;
                }
                let st = s.status.lock().unwrap().clone();
                matches!(st.as_str(), "running" | "probing" | "queued" | "finalizing")
            });
            if !busy && done >= size {
                let disk_len = data_path.metadata().map(|m| m.len()).unwrap_or(0);
                if disk_len >= size {
                    let final_name = unique_final_name(Path::new(dir), &name);
                    let final_path = Path::new(dir).join(&final_name);
                    if let Ok(saved) = finalize_file(&data_path, &final_path, &path) {
                        let saved_name = saved
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or(final_name);
                        items.push(json!({
                            "id": format!("local:{}", path.to_string_lossy()),
                            "url": url,
                            "name": saved_name,
                            "dir": dir,
                            "path": saved.to_string_lossy(),
                            "size": size,
                            "done": size,
                            "mbps": 0,
                            "status": "done",
                            "finished": true,
                            "error": "",
                            "mirrors": meta["mirrors"].as_array().cloned().unwrap_or_default(),
                            "headers": {},
                            "dns": meta["dns"].as_array().cloned().unwrap_or_default(),
                            "connections": meta["connections"].as_u64().unwrap_or(8),
                            "block_kb": meta["block_kb"].as_u64().unwrap_or(0),
                            "retries": meta["retries"].as_u64().unwrap_or(2),
                            "kind": "http",
                            "chunk_total": chunk_total,
                            "parts_total": 0,
                            "parts_done": 0,
                            "recovered": false,
                            "created": entry
                                .metadata()
                                .ok()
                                .and_then(|m| m.modified().ok())
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        }));
                        continue;
                    }
                }
            }
            let created = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            items.push(json!({
                "id": format!("local:{}", path.to_string_lossy()),
                "data_file": data_path.to_string_lossy(),
                "meta_file": path.to_string_lossy(),
                "url": url,
                "name": name,
                "dir": dir,
                "size": size,
                "done": done.min(size),
                "mbps": 0,
                "status": "paused",
                "error": "",
                "mirrors": meta["mirrors"].as_array().cloned().unwrap_or_default(),
                "headers": {},
                "dns": meta["dns"].as_array().cloned().unwrap_or_default(),
                "connections": meta["connections"].as_u64().unwrap_or(8),
                "block_kb": meta["block_kb"].as_u64().unwrap_or(0),
                "retries": meta["retries"].as_u64().unwrap_or(2),
                "etag": meta["etag"].clone(),
                "kind": "http",
                "chunk_total": chunk_total,
                "parts_total": 0,
                "parts_done": 0,
                "recovered": true,
                "created": created,
            }));
        }
    }
    items.sort_by_key(|v| std::cmp::Reverse(v["created"].as_u64().unwrap_or(0)));
    json!({"items": items})
}

/// 检查某个任务的目标文件是否已经落在磁盘上。
/// App 端用它把「其实已经下完、只是记录没来得及更新」的任务收敛成已完成，
/// 不再显示「继续下载」。
pub fn stat(args: &Value) -> Value {
    let dir = args["dir"].as_str().unwrap_or("").trim();
    let name = args["name"].as_str().unwrap_or("").trim();
    if dir.is_empty() || name.is_empty() || name.contains('/') || name.contains('\\') {
        return json!({"exists": false, "size": 0});
    }
    let path = Path::new(dir).join(name);
    match fs::metadata(&path) {
        Ok(m) if m.is_file() => json!({
            "exists": true,
            "size": m.len(),
            "path": path.to_string_lossy(),
        }),
        _ => json!({"exists": false, "size": 0}),
    }
}

pub fn delete(args: &Value) -> Result<Value, String> {
    let id = args["id"].as_str().ok_or("缺少 id")?;
    let remove_files = args["delete_files"].as_bool().unwrap_or(true);
    let state = dls()
        .lock()
        .unwrap()
        .remove(id)
        .ok_or_else(|| "任务不存在".to_string())?;
    // 目标文件锁由任务线程持有的 TargetLease 在真正退出时释放；
    // 这里提前释放会让新建的同名任务与尚未停下的旧线程同时写同一个临时文件。
    let task = crate::get_task(id).ok();
    if let Some(t) = task.as_ref() {
        t.cancel.store(true, Ordering::Relaxed);
        if remove_files {
            state.delete_on_exit.store(true, Ordering::Relaxed);
            let terminal = matches!(
                state.status.lock().unwrap().as_str(),
                "done" | "error" | "paused" | "stopped" | "cancelled"
            );
            if terminal {
                let _ = fs::remove_file(state.data_path.lock().unwrap().clone());
                let _ = fs::remove_file(state.meta_path.lock().unwrap().clone());
            }
        }
    }
    crate::tasks().lock().unwrap().remove(id);
    Ok(json!({"id": id, "removed": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_handles_multibyte_names() {
        let name = "第1集 ".to_string() + &"中".repeat(200) + ".mp4";
        let out = sanitize(&name);
        assert!(!out.is_empty());
        assert!(out.chars().count() <= 80);
        // 不能 panic，也不能产生替换字符。
        assert!(!out.contains('\u{FFFD}'));
    }

    #[test]
    fn sanitize_strips_separators_and_dots() {
        assert_eq!(sanitize("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize("..."), "download.bin");
        assert_eq!(sanitize(""), "download.bin");
    }

    #[test]
    fn name_from_url_decodes_percent() {
        assert_eq!(
            name_from_url("https://a.test/%E4%B8%AD%E6%96%87.zip?x=1"),
            "中文.zip"
        );
        assert_eq!(
            name_from_url("https://speed.cloudflare.com/__down?bytes=1"),
            "netpulse_download.bin"
        );
    }

    #[test]
    fn coverage_validation() {
        assert!(validate_coverage(&[(0, 9)], 10).is_ok());
        assert!(validate_coverage(&[(0, 4), (5, 9)], 10).is_ok());
        assert!(validate_coverage(&[(0, 4), (6, 9)], 10).is_err());
        assert!(validate_coverage(&[(0, 5), (5, 9)], 10).is_err());
        assert!(validate_coverage(&[(1, 9)], 10).is_err());
        assert!(validate_coverage(&[(0, 8)], 10).is_err());
    }

    #[test]
    fn byte_range_parsing() {
        assert_eq!(parse_byte_range("0-1023"), Some((0, 1023)));
        assert_eq!(parse_byte_range("bad"), None);
    }

    #[test]
    fn resolve_relative_urls() {
        let base = "https://cdn.test/a/b/index.m3u8";
        assert_eq!(resolve_url(base, "seg.ts"), "https://cdn.test/a/b/seg.ts");
        assert_eq!(resolve_url(base, "/root.ts"), "https://cdn.test/root.ts");
        assert_eq!(resolve_url(base, "//other.test/x"), "https://other.test/x");
    }

    #[test]
    fn hls_attr_parsing() {
        let attrs = hls_attrs("METHOD=AES-128,URI=\"key.bin\",IV=0x0102");
        assert_eq!(attrs.get("METHOD").map(String::as_str), Some("AES-128"));
        assert_eq!(attrs.get("URI").map(String::as_str), Some("key.bin"));
        assert!(hex16("000102030405060708090a0b0c0d0e0f").is_some());
        assert!(hex16("00").is_none());
    }

    #[test]
    fn unique_name_avoids_overwrite() {
        let dir = std::env::temp_dir().join(format!("netpulse-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("a.zip");
        fs::write(&file, b"x").unwrap();
        let next = unique_final_name(&dir, "a.zip");
        assert_eq!(next, "a (1).zip");
        let _ = fs::remove_dir_all(&dir);
    }

    fn entry(ip: &str, dns_idx: usize) -> CdnEntry {
        CdnEntry {
            url: "https://cdn.test/f".into(),
            ip: ip.into(),
            dns: format!("dns{}", dns_idx),
            ms: 1,
            dns_idx,
        }
    }

    #[test]
    fn content_range_parts_validate() {
        assert_eq!(
            parse_content_range_parts("bytes 100-199/1000"),
            Some((100, 199, Some(1000)))
        );
        assert_eq!(parse_content_range_parts("bytes 0-0/*"), Some((0, 0, None)));
        assert_eq!(parse_content_range_parts("bytes 199-100/1000"), None);
        assert_eq!(parse_content_range_parts("items 0-1/2"), None);
        assert!(etag_equivalent("\"abc\"", "W/\"abc\""));
        assert!(!etag_equivalent("\"abc\"", "\"abd\""));
    }

    #[test]
    fn pool_health_skips_cooling_node_and_recovers() {
        let pool = vec![entry("1.1.1.1", 0), entry("2.2.2.2", 1)];
        let health = new_node_health(&pool);
        assert_eq!(pool_pick_healthy(&pool, &health, None, 0, 0), 0);
        health_mark_fail(&health, 0, FailureKind::Reset);
        // 节点 0 在冷却期内应被跳过。
        assert_eq!(pool_pick_healthy(&pool, &health, None, 0, 0), 1);
        // 成功一次后立即恢复，冷却与失败计数清零。
        health_mark_ok(&health, 0);
        assert_eq!(pool_pick_healthy(&pool, &health, None, 0, 0), 0);
        // 全部冷却时仍能兜底返回一个节点，不会卡死。
        health_mark_fail(&health, 0, FailureKind::Reset);
        health_mark_fail(&health, 1, FailureKind::Reset);
        assert!(pool_pick_healthy(&pool, &health, None, 0, 0) < pool.len());
    }

    #[test]
    fn pool_pick_keeps_own_dns_first() {
        let pool = vec![
            entry("1.1.1.1", 0),
            entry("2.2.2.2", 1),
            entry("3.3.3.3", 0),
            entry("4.4.4.4", usize::MAX),
        ];
        // 首选 DNS 1 只有一条节点：第一次命中它，之后滑到别的 DNS 兜底。
        let own: Vec<usize> = (0..4).map(|a| pool_pick(&pool, Some(1), 0, a)).collect();
        assert_eq!(own[0], 1);
        assert!(own[1] != 1 && own[2] != 1);
        assert_ne!(own[1], own[2]); // 兜底项之间也要轮换，不能死盯一个 IP

        // 首选 DNS 0 有两条节点，组内按 rank 错开，保证同组线程不撞同一个 IP。
        assert_eq!(pool_pick(&pool, Some(0), 0, 0), 0);
        assert_eq!(pool_pick(&pool, Some(0), 1, 0), 2);
        assert!(pool_pick(&pool, Some(0), 0, 2) != 0);

        // 没有自定义 DNS：整池轮转。
        assert_eq!(pool_pick(&pool, None, 1, 0), 1);
        assert_eq!(pool_pick(&pool, None, 0, 3), 3);

        // 首选 DNS 在本池里没有任何节点：不能丢节点，整池作为兜底。
        let pick = pool_pick(&pool, Some(5), 0, 0);
        assert!(pick < pool.len());
    }

    #[test]
    fn scan_finalizes_completed_temp_file() {
        let dir = std::env::temp_dir().join(format!("netpulse-scan-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let data = dir.join(".done.bin.abcd1234abcd1234.pmdown");
        let meta = dir.join(".done.bin.abcd1234abcd1234.pmdown.json");
        fs::write(&data, vec![7u8; 10]).unwrap();
        let text = json!({
            "version": 2,
            "url": "https://example.test/done.bin",
            "name": "done.bin",
            "size": 10,
            "data_file": data.to_string_lossy(),
            "chunks": [{"start": 0, "end": 9, "done": 10}],
        })
        .to_string();
        fs::write(&meta, text).unwrap();

        let out = scan(&json!({"dir": dir.to_string_lossy()}));
        let items = out["items"].as_array().unwrap();
        // 已经下完的任务不该再出现在「可续传」列表里，而是直接落成正式文件。
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["status"], "done");
        assert_eq!(items[0]["finished"], true);
        assert!(!data.exists());
        assert!(!meta.exists());
        assert!(dir.join("done.bin").is_file());
        assert!(stat(&json!({"dir": dir.to_string_lossy(), "name": "done.bin"}))["exists"] == true);
        let _ = fs::remove_dir_all(&dir);
    }

    /// 真实网络验证：多个 worker 会分散到不同 DNS，并且任务能正常跑完。
    /// 需要外网，默认跳过（`cargo test -- --ignored`）。
    #[test]
    #[ignore]
    fn live_download_spreads_across_dns() {
        let dir = std::env::temp_dir().join(format!("netpulse-live-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let r = add(json!({
            "url": "https://proof.ovh.net/files/10Mb.dat",
            "dir": dir.to_string_lossy(),
            "name": "np-live.bin",
            "connections": 4,
            "dns_servers": ["223.5.5.5", "119.29.29.29"],
            "block_kb": 256,
        }))
        .expect("任务应能启动");
        let id = r["task_id"].as_str().unwrap().to_string();
        thread::sleep(Duration::from_millis(2500));
        let d = detail(&json!({"id": id.clone()})).unwrap();
        println!(
            "connections={} dns_total={} cdn={}",
            d["connections"], d["dns_total"], d["cdn"]
        );
        let prefs: HashSet<i64> = d["workers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["dns_pref"].as_i64())
            .collect();
        println!("worker dns_pref = {:?}", prefs);
        // 两台 DNS 都可达时应分散到两组；极端网络下只有一台可用则退化为单组。
        assert!(
            prefs.len() >= 2 || d["dns_total"].as_u64().unwrap_or(1) <= 1,
            "worker 应分散到多台 DNS: {:?}",
            prefs
        );
        for _ in 0..80 {
            let s = detail(&json!({"id": id.clone()})).unwrap()["status"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if s == "done" || s == "error" {
                println!("final status = {}", s);
                assert_eq!(s, "done", "{:?}", detail(&json!({"id": id.clone()})));
                break;
            }
            thread::sleep(Duration::from_millis(500));
        }
        let f = dir.join("np-live.bin");
        assert!(f.is_file(), "成品文件应存在");
        assert_eq!(f.metadata().unwrap().len(), 10 * 1024 * 1024);
        let _ = fs::remove_dir_all(&dir);
        let _ = delete(&json!({"id": id, "delete_files": false}));
    }

    #[test]
    fn stat_rejects_path_traversal() {
        let out = stat(&json!({"dir": "/tmp", "name": "../etc/passwd"}));
        assert_eq!(out["exists"], false);
    }

    #[test]
    fn finalize_file_moves_temp_and_removes_meta() {
        let dir = std::env::temp_dir().join(format!("netpulse-fin-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let data = dir.join(".a.bin.0123456789abcdef.pmdown");
        let meta = dir.join(".a.bin.0123456789abcdef.pmdown.json");
        let final_path = dir.join("a.bin");
        fs::write(&data, b"hello-final").unwrap();
        fs::write(&meta, b"{}").unwrap();
        let saved = finalize_file(&data, &final_path, &meta).unwrap();
        assert_eq!(saved, final_path);
        assert_eq!(fs::read(&final_path).unwrap(), b"hello-final");
        assert!(!data.exists());
        assert!(!meta.exists());

        // 目标被目录占用时改用唯一文件名，不丢数据。
        let data2 = dir.join(".b.bin.0123456789abcdef.pmdown");
        let meta2 = dir.join(".b.bin.0123456789abcdef.pmdown.json");
        fs::write(&data2, b"other").unwrap();
        fs::write(&meta2, b"{}").unwrap();
        fs::create_dir_all(dir.join("b.bin")).unwrap();
        let saved2 = finalize_file(&data2, &dir.join("b.bin"), &meta2).unwrap();
        assert_ne!(saved2, dir.join("b.bin"));
        assert_eq!(fs::read(&saved2).unwrap(), b"other");
        assert!(!data2.exists());

        // 同名成品文件已存在：保留原文件，新文件自动追加序号。
        let existing = dir.join("same.mp4");
        fs::write(&existing, b"old-file").unwrap();
        let make_temp = |tag: &str| {
            let data = dir.join(format!(".same.mp4.{}.pmdown", tag));
            let meta = dir.join(format!(".same.mp4.{}.pmdown.json", tag));
            fs::write(&data, tag.as_bytes()).unwrap();
            fs::write(&meta, b"{}").unwrap();
            (data, meta)
        };
        let (d1, m1) = make_temp("aaaa1111aaaa1111");
        let saved3 = finalize_file(&d1, &existing, &m1).unwrap();
        assert_eq!(saved3, dir.join("same (1).mp4"));
        assert_eq!(fs::read(&existing).unwrap(), b"old-file");
        assert_eq!(fs::read(&saved3).unwrap(), b"aaaa1111aaaa1111");
        let (d2, m2) = make_temp("bbbb2222bbbb2222");
        let saved4 = finalize_file(&d2, &existing, &m2).unwrap();
        assert_eq!(saved4, dir.join("same (2).mp4"));
        assert_eq!(fs::read(&existing).unwrap(), b"old-file");
        assert_eq!(fs::read(&saved4).unwrap(), b"bbbb2222bbbb2222");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_status_distinguishes_pause_and_stop() {
        assert_eq!(cancel_status(false), "paused");
        assert_eq!(cancel_status(true), "stopped");
        assert!(pause(&json!({})).is_err());
        assert!(stop(&json!({"id": "not-exist"})).is_err());
    }

    #[test]
    fn pause_and_stop_keep_distinct_states() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicBool;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = stop_srv.clone();
        let total: u64 = 8 * 1024 * 1024;
        let srv = thread::spawn(move || {
            while !stop_srv_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = stream;
                            let mut first = String::new();
                            if reader.read_line(&mut first).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut range: Option<(u64, u64)> = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0
                                    || line == "\r\n"
                                    || line == "\n"
                                {
                                    break;
                                }
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("range: bytes=")
                                {
                                    let v = v.trim();
                                    if let Some((a, b)) = v.split_once('-') {
                                        if let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>())
                                        {
                                            range = Some((a, b));
                                        }
                                    }
                                }
                            }
                            if first.starts_with("HEAD ") {
                                let _ = write!(writer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n", total);
                                let _ = writer.flush();
                                return;
                            }
                            let (start, end) = range.unwrap_or((0, total - 1));
                            let end = end.min(total - 1);
                            let len = end.saturating_sub(start) + 1;
                            let _ = write!(writer, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", start, end, total, len);
                            let mut left = len;
                            let block = vec![9u8; 8192];
                            while left > 0 {
                                let n = left.min(block.len() as u64) as usize;
                                if writer.write_all(&block[..n]).is_err() {
                                    break;
                                }
                                left -= n as u64;
                                thread::sleep(Duration::from_millis(8));
                            }
                            let _ = writer.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("netpulse-ctl-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let start_task = |name: &str| {
            add(json!({
                "url": format!("http://{}/big.bin", addr),
                "dir": dir.to_string_lossy(),
                "name": name,
                "connections": 1,
                "block_kb": 64,
                "retries": 1,
            }))
            .unwrap()["task_id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let wait_status = |id: &str, want: &[&str]| {
            for _ in 0..150 {
                let s = detail(&json!({"id": id})).unwrap()["status"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if want.contains(&s.as_str()) {
                    return s;
                }
                thread::sleep(Duration::from_millis(30));
            }
            detail(&json!({"id": id})).unwrap()["status"]
                .as_str()
                .unwrap_or("")
                .to_string()
        };

        // 暂停：running/probing -> paused
        let id1 = start_task("pause.bin");
        let _ = wait_status(&id1, &["running", "downloading"]);
        thread::sleep(Duration::from_millis(80));
        pause(&json!({"id": id1})).unwrap();
        assert_eq!(
            wait_status(&id1, &["paused", "error", "done", "stopped"]),
            "paused"
        );
        // 已暂停任务再次开始前的状态可被 stop 幂等保留
        assert_eq!(stop(&json!({"id": id1})).unwrap()["status"], "paused");
        let _ = delete(&json!({"id": id1, "delete_files": true}));

        // 停止：running -> stopped，且与 paused 区分
        let id2 = start_task("stop.bin");
        let _ = wait_status(&id2, &["running", "downloading"]);
        thread::sleep(Duration::from_millis(80));
        stop(&json!({"id": id2})).unwrap();
        assert_eq!(
            wait_status(&id2, &["stopped", "error", "done", "paused"]),
            "stopped"
        );
        let _ = delete(&json!({"id": id2, "delete_files": true}));

        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_change_mid_download_fails_cleanly_without_corrupting() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = stop_srv.clone();
        let total: u64 = 4096;
        let srv = thread::spawn(move || {
            while !stop_srv_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = stream;
                            let mut first = String::new();
                            if reader.read_line(&mut first).unwrap_or(0) == 0 {
                                return;
                            }
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0
                                    || line == "\r\n"
                                    || line == "\n"
                                {
                                    break;
                                }
                            }
                            if first.starts_with("HEAD ") {
                                let _ = write!(writer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n", total);
                            } else if first.starts_with("GET ") {
                                // 探测之后源文件被替换：长度相同但 ETag 已变化。
                                let _ = write!(writer, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n", total - 1, total, total);
                                let _ = writer.write_all(&vec![7u8; total as usize]);
                            }
                            let _ = writer.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("netpulse-changed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let id = add(json!({
            "url": format!("http://{}/same-size.bin", addr),
            "dir": dir.to_string_lossy(),
            "name": "same-size.bin",
            "connections": 1,
            "block_kb": 64,
            "retries": 1,
        }))
        .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut status = String::new();
        for _ in 0..120 {
            status = detail(&json!({"id": id})).unwrap()["status"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if matches!(status.as_str(), "error" | "done" | "stopped" | "paused") {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(status, "error");
        let err = detail(&json!({"id": id})).unwrap()["error"]
            .as_str()
            .unwrap_or("")
            .to_string();
        assert!(err.contains("源文件已变化"), "err={err}");
        assert!(!dir.join("same-size.bin").exists());

        let _ = delete(&json!({"id": id, "delete_files": true}));
        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interrupted_range_body_resumes_from_offset_and_verifies_bytes() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_thread = stop_srv.clone();
        let first_abort = Arc::new(AtomicBool::new(true));
        let first_abort_srv = first_abort.clone();
        let total: u64 = 512 * 1024;
        let expected: Arc<Vec<u8>> = Arc::new((0..total).map(|i| (i % 251) as u8).collect());
        let expected_srv = expected.clone();
        let srv = thread::spawn(move || {
            while !stop_srv_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let expected = expected_srv.clone();
                        let first_abort = first_abort_srv.clone();
                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut writer = stream;
                            let mut first = String::new();
                            if reader.read_line(&mut first).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut range: Option<(u64, u64)> = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0
                                    || line == "\r\n"
                                    || line == "\n"
                                {
                                    break;
                                }
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("range: bytes=")
                                {
                                    let v = v.trim();
                                    if let Some((a, b)) = v.split_once('-') {
                                        if let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>())
                                        {
                                            range = Some((a, b));
                                        }
                                    }
                                }
                            }
                            if first.starts_with("HEAD ") {
                                let _ = write!(writer, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n", total);
                                let _ = writer.flush();
                                return;
                            }
                            let (start, end) = range.unwrap_or((0, total - 1));
                            let end = end.min(total - 1);
                            let len = end.saturating_sub(start) + 1;
                            let _ = write!(writer, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", start, end, total, len);
                            let body = &expected[start as usize..=end as usize];
                            if first_abort.swap(false, Ordering::SeqCst) {
                                // 模拟移动网络中途断流：只发一半就关闭连接。
                                let cut = (body.len() / 2).max(1);
                                let _ = writer.write_all(&body[..cut]);
                                let _ = writer.flush();
                                return;
                            }
                            let _ = writer.write_all(body);
                            let _ = writer.flush();
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("netpulse-resume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let id = add(json!({
            "url": format!("http://{}/resume.bin", addr),
            "dir": dir.to_string_lossy(),
            "name": "resume.bin",
            "connections": 2,
            "block_kb": 32,
            "retries": 2,
        }))
        .unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut status = String::new();
        for _ in 0..200 {
            status = detail(&json!({"id": id})).unwrap()["status"]
                .as_str()
                .unwrap_or("")
                .to_string();
            if matches!(status.as_str(), "done" | "error" | "stopped" | "paused") {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        assert_eq!(
            status,
            "done",
            "detail={}",
            detail(&json!({"id": id})).unwrap()
        );
        assert!(!first_abort.load(Ordering::Relaxed), "模拟断流未被触发");
        let got = fs::read(dir.join("resume.bin")).unwrap();
        assert_eq!(got.len() as u64, total);
        assert_eq!(got.as_slice(), expected.as_slice());

        let _ = delete(&json!({"id": id, "delete_files": true}));
        stop_srv.store(true, Ordering::Relaxed);
        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_active_setting_clamps_and_applies() {
        assert_eq!(max_active(), 3);
        let r = set_max_active(&json!({"max_active": 99})).unwrap();
        assert_eq!(r["max_active"], 10);
        assert_eq!(max_active(), 10);
        let _ = set_max_active(&json!({"max_active": 0})).unwrap();
        assert_eq!(max_active(), 1);
        let _ = set_max_active(&json!({"max_active": 3})).unwrap();
        assert_eq!(max_active(), 3);
        assert!(set_max_active(&json!({})).is_err());
    }
}
