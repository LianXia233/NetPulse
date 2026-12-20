//! NetPulse · Rust core (FFI 入口)
//!
//! 设计：单个 `np_call(json)` 入口 + 任务轮询模型。
//! Dart 侧用一个 DynamicLibrary 打开 libnetpulse_core.so，发送 JSON 命令。

mod diag;
mod dl_sched;
mod dns;
mod download;
mod http;
pub mod ipdb;
pub mod ipgeo;
mod netfail;
mod speed;
mod webfetch;

use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::CStr;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub struct Task {
    pub kind: String,
    pub cancel: Arc<AtomicBool>,
    pub events: Arc<Mutex<Vec<Value>>>,
    pub status: Arc<Mutex<String>>,
    pub summary: Arc<Mutex<Option<Value>>>,
}

impl Task {
    pub fn emit(&self, v: Value) {
        let mut ev = self.events.lock().unwrap();
        if ev.len() < 4000 {
            ev.push(v);
        }
    }

    pub fn finish(&self, status: &str, summary: Value) {
        *self.summary.lock().unwrap() = Some(summary);
        *self.status.lock().unwrap() = status.to_string();
    }

    pub fn set_status(&self, status: &str) {
        *self.status.lock().unwrap() = status.to_string();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

static TASKS: OnceLock<Mutex<HashMap<String, Arc<Task>>>> = OnceLock::new();
static SEQ: AtomicU64 = AtomicU64::new(1);

/// 密码学随机字节：优先读 `/dev/urandom`，失败时退化为时间 + 地址混合的 splitmix64。
/// 用于 DNS/STUN 事务 ID、测速随机偏移与上传载荷种子等安全相关场景。
pub fn rand_bytes(buf: &mut [u8]) {
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(buf).is_ok() {
            return;
        }
    }
    static CTR: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stack_mark = &CTR as *const AtomicU64 as u64;
    let mut s =
        now ^ stack_mark.rotate_left(17) ^ CTR.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    for chunk in buf.chunks_mut(8) {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

pub fn rand_u64() -> u64 {
    let mut b = [0u8; 8];
    rand_bytes(&mut b);
    u64::from_le_bytes(b)
}

pub fn tasks() -> &'static Mutex<HashMap<String, Arc<Task>>> {
    TASKS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn new_task(kind: &str) -> (String, Arc<Task>) {
    let id = format!("t{}", SEQ.fetch_add(1, Ordering::SeqCst));
    let task = Arc::new(Task {
        kind: kind.to_string(),
        cancel: Arc::new(AtomicBool::new(false)),
        events: Arc::new(Mutex::new(Vec::new())),
        status: Arc::new(Mutex::new("running".to_string())),
        summary: Arc::new(Mutex::new(None)),
    });
    tasks().lock().unwrap().insert(id.clone(), task.clone());
    (id, task)
}

/// 后台任务统一入口：任何 panic 都转成任务错误，而不是让整个进程 abort。
pub fn spawn_task<F>(task: Arc<Task>, f: F)
where
    F: FnOnce(Arc<Task>) + Send + 'static,
{
    std::thread::spawn(move || {
        let runner = task.clone();
        let failed = catch_unwind(AssertUnwindSafe(|| f(runner))).is_err();
        if failed {
            task.emit(json!({"type": "error", "message": "core panic"}));
            task.finish("error", json!({"error": "core panic"}));
        }
    });
}

pub fn get_task(id: &str) -> Result<Arc<Task>, String> {
    tasks()
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| "任务不存在".to_string())
}

fn handle(cmd: &str, args: &Value) -> Result<Value, String> {
    match cmd {
        "ping" => Ok(json!({"pong": true})),
        "version" => Ok(json!({
            "core": env!("CARGO_PKG_VERSION"),
            "engine": "netpulse-core-rust",
            "features": ["multi_cdn", "multi_dns", "download", "upload", "dns", "ping", "nat", "trace", "iperf", "web_fetch"]
        })),
        "start_speed" => speed::start(args.clone()),
        "start_download" => download::add(args.clone()),
        "resource_links" => download::resolve_resource_links(args),
        "dl_list" => Ok(download::list()),
        "dl_scan" => Ok(download::scan(args)),
        "dl_stat" => Ok(download::stat(args)),
        "dl_detail" => download::detail(args),
        "dl_delete" => download::delete(args),
        "dl_set_max_active" => download::set_max_active(args),
        "dl_pause" => download::pause(args),
        "dl_stop" => download::stop(args),
        "start_dns" => diag::start_dns(args.clone()),
        "start_ping" => diag::start_ping(args.clone()),
        "start_nat" => diag::start_nat(args.clone()),
        "start_trace" => diag::start_trace(args.clone()),
        "start_iperf" => diag::start_iperf(args.clone()),
        "web_fetch" => webfetch::fetch(args),
        "ipdb_update" => ipgeo::update(args),
        "ipdb_info" => ipgeo::info(args),
        "ipdb_lookup" => ipgeo::lookup(args),
        "ipdb_lookup_many" => ipgeo::lookup_many(args),
        "ipdb_egress" => ipgeo::egress(args),
        "dns_resolve" => ipgeo::resolve_host(args),
        "ip_geo_auto" => ipgeo::api_auto(args),
        "ip_geo_auto_batch" => ipgeo::api_auto_batch(args),
        "ip_type" => ipgeo::ip_type(args),
        "ip_api" => ipgeo::api(args),
        "task_poll" => {
            let id = args["id"].as_str().ok_or("缺少任务 id")?;
            let task = get_task(id)?;
            let mut ev = task.events.lock().unwrap();
            let events: Vec<Value> = ev.drain(..).collect();
            drop(ev);
            Ok(json!({
                "id": id,
                "kind": task.kind,
                "status": *task.status.lock().unwrap(),
                "events": events,
                "summary": *task.summary.lock().unwrap(),
            }))
        }
        "task_cancel" => {
            let id = args["id"].as_str().ok_or("缺少任务 id")?;
            let task = get_task(id)?;
            let finished = matches!(
                task.status.lock().unwrap().as_str(),
                "done" | "error" | "cancelled" | "paused"
            );
            if !finished {
                task.cancel.store(true, Ordering::Relaxed);
                task.set_status("cancelling");
            }
            Ok(json!({"id": id}))
        }
        "task_dispose" => {
            let id = args["id"].as_str().ok_or("缺少任务 id")?;
            tasks().lock().unwrap().remove(id);
            Ok(json!({"id": id}))
        }
        other => Err(format!("未知命令: {}", other)),
    }
}

fn dispatch(raw: &str) -> String {
    let parsed: Result<Value, _> = serde_json::from_str(raw);
    let v = match parsed {
        Ok(v) => v,
        Err(e) => {
            return json!({"ok": false, "error": format!("JSON 解析失败: {}", e)}).to_string()
        }
    };
    let cmd = v["cmd"].as_str().unwrap_or("");
    let args = v.get("args").cloned().unwrap_or_else(|| json!({}));
    match handle(cmd, &args) {
        Ok(data) => json!({"ok": true, "data": data}).to_string(),
        Err(e) => json!({"ok": false, "error": e}).to_string(),
    }
}

/// 把响应字符串打包成 `[u32 LE 长度][UTF-8 字节]` 的 malloc 缓冲区，
/// 避免 Dart 侧靠逐字节扫描 NUL 来找结尾（大响应会被 8MB 上限截断）。
fn into_framed_buf(out: String) -> *mut c_char {
    let clean = out.replace('\u{0}', "");
    let bytes = clean.as_bytes();
    let len = bytes.len() as u32;
    unsafe {
        let p = libc::malloc(4 + bytes.len()) as *mut u8;
        if p.is_null() {
            return std::ptr::null_mut();
        }
        std::ptr::copy_nonoverlapping(len.to_le_bytes().as_ptr(), p, 4);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(4), bytes.len());
        p as *mut c_char
    }
}

/// # Safety
/// `req` 必须是有效的、以 NUL 结尾的 C 字符串指针，或为空指针。
/// 返回 `[u32 LE 长度][UTF-8 JSON]` 的缓冲区，必须用 `np_free` 释放。
#[no_mangle]
pub unsafe extern "C" fn np_call(req: *const c_char) -> *mut c_char {
    let raw = if req.is_null() {
        String::new()
    } else {
        CStr::from_ptr(req).to_string_lossy().to_string()
    };
    let out = std::panic::catch_unwind(|| dispatch(&raw))
        .unwrap_or_else(|_| json!({"ok": false, "error": "core panic"}).to_string());
    into_framed_buf(out)
}

/// # Safety
/// 返回值必须用 `np_free` 释放。
#[no_mangle]
pub extern "C" fn np_version() -> *mut c_char {
    into_framed_buf("netpulse-core 0.1.0".to_string())
}

/// # Safety
/// `len` 任意，分配失败返回空指针。
#[no_mangle]
pub extern "C" fn np_alloc(len: u32) -> *mut u8 {
    unsafe { libc::malloc(len as usize) as *mut u8 }
}

/// # Safety
/// `ptr` 必须来自 `np_alloc`，且只能释放一次。
#[no_mangle]
pub unsafe extern "C" fn np_dealloc(ptr: *mut u8) {
    if !ptr.is_null() {
        libc::free(ptr as *mut libc::c_void);
    }
}

/// # Safety
/// `ptr` 必须来自 `np_call`/`np_version` 的返回值，且只能释放一次。
#[no_mangle]
pub unsafe extern "C" fn np_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        libc::free(ptr as *mut libc::c_void);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn rand_not_degenerate() {
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        rand_bytes(&mut a);
        rand_bytes(&mut b);
        assert_ne!(a, b);
        assert_ne!(a, [0u8; 16]);
    }

    #[test]
    fn np_call_returns_length_framed_payload() {
        let req = CString::new(r#"{"cmd":"ping"}"#).unwrap();
        unsafe {
            let p = np_call(req.as_ptr());
            assert!(!p.is_null());
            let len = std::ptr::read_unaligned(p as *const u32) as usize;
            let slice = std::slice::from_raw_parts(p.add(4) as *const u8, len);
            let text = std::str::from_utf8(slice).unwrap();
            assert!(text.contains("\"pong\":true"), "{text}");
            np_free(p);
        }
    }
}
