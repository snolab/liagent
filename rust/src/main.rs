use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{self, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SEND_MAX: usize = 900;
const BACKLOG_MS: i64 = 10 * 60_000;
const FALLBACK_POLL_MS: i32 = 5000;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, handle_signal as *const () as libc::sighandler_t);
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn new_id() -> String {
    let mut bytes = [0u8; 4];
    if let Ok(mut f) = File::open("/dev/urandom") {
        if f.read_exact(&mut bytes).is_ok() {
            return format!(
                "{:02x}{:02x}{:02x}{:02x}",
                bytes[0], bytes[1], bytes[2], bytes[3]
            );
        }
    }
    let mix = (now_ms() as u64) ^ ((process::id() as u64) << 16);
    format!("{:08x}", (mix & 0xffff_ffff) as u32)
}

fn resolve_dir(explicit: Option<String>) -> PathBuf {
    if let Some(d) = explicit {
        return PathBuf::from(d);
    }
    if let Ok(d) = env::var("LIAGENT_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    PathBuf::from(".liagent")
}

fn log_path(dir: &Path) -> PathBuf {
    dir.join("chat.jsonl")
}

fn append_json(path: &Path, val: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_string(val).map_err(io::Error::other)?;
    line.push('\n');
    f.write_all(line.as_bytes())
}

fn parse_jsonl(content: &str) -> Vec<Value> {
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn read_log(dir: &Path) -> Vec<Value> {
    match fs::read(log_path(dir)) {
        Ok(b) => parse_jsonl(&String::from_utf8_lossy(&b)),
        Err(_) => Vec::new(),
    }
}

/// Identity of the file behind a path, so a log that was replaced (rotated, reset by rename) is read from the start.
#[cfg(unix)]
fn file_id(m: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino())
}
#[cfg(not(unix))]
fn file_id(_m: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Follows an append-only JSONL log: each `read_new` returns the complete lines added since the last call.
/// Offsets are byte offsets into the file and the cut is made at the last raw `\n` *before* decoding, so invalid
/// UTF-8 (decoded lossily, which changes lengths) can never shift the offset; a trailing partial line (a write still
/// in progress) waits for the next call. Truncation or a replaced file restarts at 0. Only the new tail is read.
struct LogTail {
    path: PathBuf,
    offset: u64,
    id: (u64, u64),
}

impl LogTail {
    /// Start at the current end: only lines written from now on.
    fn at_end(path: PathBuf) -> Self {
        let (offset, id) = fs::metadata(&path)
            .map(|m| (m.len(), file_id(&m)))
            .unwrap_or((0, (0, 0)));
        Self { path, offset, id }
    }

    fn read_new(&mut self) -> Vec<Value> {
        let Ok(meta) = fs::metadata(&self.path) else {
            return Vec::new();
        };
        let (size, id) = (meta.len(), file_id(&meta));
        if id != self.id || size < self.offset {
            self.offset = 0; // replaced or truncated
            self.id = id;
        }
        if size == self.offset {
            return Vec::new();
        }
        let Ok(mut f) = File::open(&self.path) else {
            return Vec::new();
        };
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity((size - self.offset) as usize);
        if f.take(size - self.offset).read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let Some(nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return Vec::new(); // only a partial line so far
        };
        self.offset += (nl + 1) as u64;
        parse_jsonl(&String::from_utf8_lossy(&buf[..=nl]))
    }
}

/// Strings that name the host app / repo conventions; generic by default, set by env for a given deployment.
struct Cfg {
    /// where the user typed (delivery header): LIAGENT_CHAT_LABEL, default "chat box"
    chat_label: String,
    /// the command an agent answers with: LIAGENT_REPLY_CMD, default "liagent-rs say"
    reply_cmd: String,
    /// relay's instruction line; {id} {name} {reply} are filled in: LIAGENT_RELAY_NOTE
    relay_note: String,
}

impl Cfg {
    fn defaults() -> Self {
        Self {
            chat_label: "chat box".into(),
            reply_cmd: "liagent-rs say".into(),
            relay_note: "(chat message from the user — answer with: {reply} --as {name} --speak \"…\" \"…\")".into(),
        }
    }

    fn from_env() -> Self {
        let mut c = Self::defaults();
        let get = |k: &str| env::var(k).ok().filter(|v| !v.trim().is_empty());
        if let Some(v) = get("LIAGENT_CHAT_LABEL") {
            c.chat_label = v;
        }
        if let Some(v) = get("LIAGENT_REPLY_CMD") {
            c.reply_cmd = v;
        }
        if let Some(v) = get("LIAGENT_RELAY_NOTE") {
            c.relay_note = v;
        }
        c
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn is_valid_bcp47(lang: &str) -> bool {
    let parts: Vec<&str> = lang.split('-').collect();
    match parts.as_slice() {
        [primary] => {
            (2..=3).contains(&primary.len()) && primary.bytes().all(|b| b.is_ascii_lowercase())
        }
        [primary, region] => {
            (2..=3).contains(&primary.len())
                && primary.bytes().all(|b| b.is_ascii_lowercase())
                && region.len() == 2
                && region.bytes().all(|b| b.is_ascii_uppercase())
        }
        _ => false,
    }
}

fn is_valid_same_site_path(p: &str) -> bool {
    let bytes = p.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'/' && bytes[1] != b'/'
}

fn is_valid_http_url(u: &str) -> bool {
    (u.starts_with("http://") || u.starts_with("https://"))
        && u.len() > 8
        && !u.chars().any(char::is_whitespace)
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe { libc::kill(pid, 0) == 0 }
}

fn cmd_say(dir: &Path, args: &[String]) -> i32 {
    let mut lang: Option<String> = None;
    let mut speak: Option<String> = None;
    let mut voice: Option<String> = None;
    let mut as_name: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--lang" if i + 1 < args.len() => {
                lang = Some(args[i + 1].clone());
                i += 2;
            }
            "--speak" if i + 1 < args.len() => {
                speak = Some(args[i + 1].trim().to_string());
                i += 2;
            }
            "--voice" if i + 1 < args.len() => {
                voice = Some(args[i + 1].trim().to_string());
                i += 2;
            }
            "--as" if i + 1 < args.len() => {
                as_name = Some(args[i + 1].trim().to_string());
                i += 2;
            }
            _ => {
                rest.push(args[i].clone());
                i += 1;
            }
        }
    }

    if let Some(ref l) = lang {
        if !is_valid_bcp47(l) {
            eprintln!("--lang wants a BCP 47 tag like fr-FR");
            return 1;
        }
    }

    let joined = rest.join(" ");
    let raw_body = if joined == "-" {
        let mut buf = String::new();
        if io::stdin().read_to_string(&mut buf).is_err() {
            return 1;
        }
        buf
    } else {
        joined
    };
    let body = raw_body.trim();
    if body.is_empty() {
        eprintln!(
            "usage: liagent-rs say [--as agy] [--lang fr-FR] [--speak \"spoken\"] \"text\" | -"
        );
        return 1;
    }

    let as_clean = as_name.filter(|s| !s.is_empty());
    let text = match &as_clean {
        Some(a) => format!("【{}】{}", a, body),
        None => body.to_string(),
    };
    let id = new_id();
    let label = as_clean.as_deref().unwrap_or("agent");

    let mut obj = Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("from".into(), json!("agent"));
    obj.insert("label".into(), json!(label));
    obj.insert("text".into(), json!(truncate_chars(&text, 20_000)));
    obj.insert("at".into(), json!(now_ms()));
    if let Some(ref l) = lang {
        obj.insert("lang".into(), json!(l));
    }
    let has_speak = speak.as_ref().is_some_and(|s| !s.is_empty());
    if let Some(ref s) = speak {
        if !s.is_empty() {
            obj.insert("speak".into(), json!(truncate_chars(s, 5_000)));
        }
    }
    if let Some(ref v) = voice {
        if !v.is_empty() {
            obj.insert("voice".into(), json!(v));
        }
    }

    if let Err(e) = append_json(&log_path(dir), &Value::Object(obj)) {
        eprintln!("say: failed to write log: {e}");
        return 1;
    }

    let lang_tag = lang
        .as_ref()
        .map(|l| format!(" ({l})"))
        .unwrap_or_default();
    let speak_tag = if has_speak { " +speak" } else { "" };
    println!("said {id}{lang_tag}{speak_tag}");
    0
}

fn cmd_goto(dir: &Path, args: &[String]) -> i32 {
    let path = args.first().map(String::as_str).unwrap_or("");
    if !is_valid_same_site_path(path) {
        eprintln!("usage: liagent-rs goto /<path> [\"why\"]");
        return 1;
    }
    let why = args[1..].join(" ").trim().to_string();
    let mut obj = Map::new();
    obj.insert("kind".into(), json!("goto"));
    obj.insert("path".into(), json!(path));
    obj.insert("at".into(), json!(now_ms()));
    if !why.is_empty() {
        obj.insert("why".into(), json!(why));
    }
    if let Err(e) = append_json(&log_path(dir), &Value::Object(obj)) {
        eprintln!("goto: failed to write log: {e}");
        return 1;
    }
    println!("goto requested: {path}");
    0
}

fn cmd_reload(dir: &Path, args: &[String]) -> i32 {
    let why = args.join(" ").trim().to_string();
    let mut obj = Map::new();
    obj.insert("kind".into(), json!("reload"));
    obj.insert("at".into(), json!(now_ms()));
    if !why.is_empty() {
        obj.insert("why".into(), json!(why));
    }
    if let Err(e) = append_json(&log_path(dir), &Value::Object(obj)) {
        eprintln!("reload: failed to write log: {e}");
        return 1;
    }
    if why.is_empty() {
        println!("reload requested");
    } else {
        println!("reload requested: {why}");
    }
    0
}

fn cmd_link(dir: &Path, args: &[String]) -> i32 {
    let url = args.first().map(String::as_str).unwrap_or("");
    if !is_valid_http_url(url) {
        eprintln!("usage: liagent-rs link <https://…> [\"title\"]");
        return 1;
    }
    let title_joined = args[1..].join(" ").trim().to_string();
    let title = if title_joined.is_empty() {
        url.to_string()
    } else {
        title_joined
    };
    let obj = json!({
        "url": url,
        "title": title,
        "at": now_ms(),
    });
    if let Err(e) = append_json(&dir.join("links.jsonl"), &obj) {
        eprintln!("link: failed to write links.jsonl: {e}");
        return 1;
    }
    println!("link posted: {title}");
    0
}

fn read_target(dir: &Path) -> String {
    if let Ok(t) = env::var("LIAGENT_TO") {
        let s = t.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    fs::read_to_string(dir.join("target"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn format_delivery_text(dir: &Path, cfg: &Cfg, m: &Value) -> String {
    let id = m.get("id").and_then(Value::as_str).unwrap_or("?");
    let label = m.get("label").and_then(Value::as_str).unwrap_or("");
    let page = label.split_whitespace().next().unwrap_or("?");
    let header = format!(
        "[liagent {id}] the user wrote in the {} ({page}) — reply: {} \"...\"\n",
        cfg.chat_label, cfg.reply_cmd
    );
    let mut text = String::new();
    if let Some(ctx) = m.get("ctx").and_then(Value::as_str) {
        if !ctx.is_empty() {
            text.push_str(&format!("〔页面上下文：{ctx}〕\n"));
        }
    }
    if let Some(voice) = m.get("voice").and_then(Value::as_str) {
        if !voice.is_empty() {
            text.push_str(&format!("〔语音：{voice}〕\n"));
        }
    }
    text.push_str(m.get("text").and_then(Value::as_str).unwrap_or(""));

    let header_len = header.chars().count();
    let text_len = text.chars().count();
    if header_len + text_len <= SEND_MAX {
        return format!("{header}{text}");
    }
    let inbox = dir.join("inbox");
    let _ = fs::create_dir_all(&inbox);
    let path = inbox.join(format!("{id}.txt"));
    let _ = fs::write(&path, &text);
    let path_str = path.to_string_lossy();
    let room = SEND_MAX.saturating_sub(header_len + path_str.chars().count() + 40);
    let preview: String = text.chars().take(room).collect();
    format!("{header}{preview}… ({text_len} chars; the whole message: {path_str})")
}

fn deliver_one(dir: &Path, cfg: &Cfg, m: &Value) -> bool {
    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
    let text = format_delivery_text(dir, cfg, m);
    let to = read_target(dir);
    if env::var("LIAGENT_DRY").as_deref() == Ok("1") {
        let target_disp = if to.is_empty() { "(no target)" } else { &to };
        println!("would send to {target_disp}:\n{text}");
        return true;
    }
    if to.is_empty() {
        let _ = append_json(
            &log_path(dir),
            &json!({
                "kind": "delivery",
                "id": id,
                "ok": false,
                "error": "no agent connected (target is empty)",
                "at": now_ms(),
            }),
        );
        return false;
    }
    let out = Command::new("ay")
        .args(["send", &to, &text, "--force", "--raw"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match out {
        Ok(o) => {
            let ok = o.status.success();
            let mut obj = Map::new();
            obj.insert("kind".into(), json!("delivery"));
            obj.insert("id".into(), json!(id));
            obj.insert("ok".into(), json!(ok));
            obj.insert("to".into(), json!(to));
            obj.insert("at".into(), json!(now_ms()));
            if !ok {
                let stderr = String::from_utf8_lossy(&o.stderr);
                let last_line = stderr
                    .trim()
                    .lines()
                    .last()
                    .map(String::from)
                    .unwrap_or_else(|| format!("ay send exit {:?}", o.status.code()));
                obj.insert("error".into(), json!(truncate_chars(&last_line, 200)));
            }
            let _ = append_json(&log_path(dir), &Value::Object(obj));
            ok
        }
        Err(e) => {
            let _ = append_json(
                &log_path(dir),
                &json!({
                    "kind": "delivery",
                    "id": id,
                    "ok": false,
                    "to": to,
                    "error": truncate_chars(&format!("ay spawn failed: {e}"), 200),
                    "at": now_ms(),
                }),
            );
            false
        }
    }
}

fn cmd_deliver(dir: &Path, args: &[String]) -> i32 {
    let Some(id) = args.first() else {
        eprintln!("usage: liagent-rs deliver <message-id>");
        return 1;
    };
    let lines = read_log(dir);
    let found = lines.iter().find(|l| {
        l.get("id").and_then(Value::as_str) == Some(id.as_str())
            && l.get("from").and_then(Value::as_str) == Some("owner")
    });
    match found {
        Some(m) => {
            if deliver_one(dir, &Cfg::from_env(), m) {
                0
            } else {
                1
            }
        }
        None => {
            eprintln!("deliver: no owner message {id}");
            1
        }
    }
}

/// Wait for a filesystem event in `dir` (Linux: inotify on the folder, so a replaced or newly created log is
/// noticed too), at most `timeout_ms`. Elsewhere: a short sleep, i.e. stat polling every POLL_MS.
#[cfg(target_os = "linux")]
struct DirWatcher {
    fd: i32,
}

#[cfg(not(target_os = "linux"))]
struct DirWatcher;

#[cfg(not(target_os = "linux"))]
impl DirWatcher {
    const POLL_MS: i32 = 250;
    fn new(dir: &Path) -> Self {
        let _ = fs::create_dir_all(dir);
        Self
    }
    fn wait(&self, timeout_ms: i32) {
        let ms = timeout_ms.clamp(0, Self::POLL_MS) as u64;
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

#[cfg(target_os = "linux")]
impl DirWatcher {
    fn new(dir: &Path) -> Self {
        let _ = fs::create_dir_all(dir);
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd >= 0 {
            if let Ok(cpath) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) {
                unsafe {
                    libc::inotify_add_watch(
                        fd,
                        cpath.as_ptr(),
                        libc::IN_MODIFY | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_CLOSE_WRITE,
                    );
                }
            }
        }
        Self { fd }
    }

    fn wait(&self, timeout_ms: i32) {
        if self.fd < 0 {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms as u64));
            return;
        }
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let n = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if n > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 4096];
            loop {
                let r = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut _, buf.len()) };
                if r <= 0 {
                    break;
                }
            }
            // Fold burst writes (~20ms)
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for DirWatcher {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

struct PidGuard {
    path: PathBuf,
    pid: u32,
}

impl PidGuard {
    fn new(path: PathBuf) -> io::Result<Self> {
        let pid = process::id();
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&path, pid.to_string())?;
        Ok(Self { path, pid })
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        if let Ok(s) = fs::read_to_string(&self.path) {
            if s.trim() == self.pid.to_string() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

fn cmd_monitor(dir: &Path) -> i32 {
    install_signal_handlers();
    let _guard = match PidGuard::new(dir.join("monitor.pid")) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("monitor: failed to write monitor.pid: {e}");
            return 1;
        }
    };

    let lp = log_path(dir);
    let mut tail = LogTail::at_end(lp.clone());
    let mut delivered: HashSet<String> = read_log(dir)
        .into_iter()
        .filter(|l| l.get("kind").and_then(Value::as_str) == Some("delivery"))
        .filter_map(|l| l.get("id").and_then(Value::as_str).map(String::from))
        .collect();

    println!("[liagent monitor] watching {}", lp.display());
    let _ = io::stdout().flush();

    let watcher = DirWatcher::new(dir);
    while !STOP.load(Ordering::SeqCst) {
        watcher.wait(FALLBACK_POLL_MS);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        for l in tail.read_new() {
            if l.get("kind").and_then(Value::as_str) == Some("delivery") {
                if let Some(id) = l.get("id").and_then(Value::as_str) {
                    delivered.insert(id.to_string());
                }
                continue;
            }
            if l.get("from").and_then(Value::as_str) != Some("owner") {
                continue;
            }
            let Some(id) = l.get("id").and_then(Value::as_str) else {
                continue;
            };
            if delivered.contains(id) {
                continue;
            }
            delivered.insert(id.to_string());
            let page = l
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("?");
            let ctx = l
                .get("ctx")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" 〔页面上下文：{}〕", s.replace(['\r', '\n'], " ")))
                .unwrap_or_default();
            let voice = l
                .get("voice")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" 〔语音：{s}〕"))
                .unwrap_or_default();
            let text = l
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace("\r\n", " ⏎ ")
                .replace('\n', " ⏎ ");
            println!("[liagent {id}] ({page}){ctx}{voice} {text}");
            let _ = io::stdout().flush();
            let _ = append_json(
                &lp,
                &json!({
                    "kind": "delivery",
                    "id": id,
                    "ok": true,
                    "to": "monitor",
                    "at": now_ms(),
                }),
            );
        }
    }
    0
}

fn monitor_alive(dir: &Path) -> bool {
    fs::read_to_string(dir.join("monitor.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .is_some_and(pid_alive)
}

fn cmd_watch(dir: &Path) -> i32 {
    install_signal_handlers();
    let lock = dir.join("watch.pid");
    if let Ok(s) = fs::read_to_string(&lock) {
        if let Ok(pid) = s.trim().parse::<i32>() {
            if pid != process::id() as i32 && pid_alive(pid) {
                eprintln!("watch: already running as pid {pid}");
                return 0;
            }
        }
    }
    let _guard = match PidGuard::new(lock) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("watch: failed to write watch.pid: {e}");
            return 1;
        }
    };
    let started = now_ms();
    let lp = log_path(dir);
    eprintln!("watch: pid {}, {}", process::id(), lp.display());

    let cfg = Cfg::from_env();
    // (size, mtime, file identity): a replaced log with the same size and mtime still counts as changed
    let mut last: Option<(u64, SystemTime, (u64, u64))> = None;
    let watcher = DirWatcher::new(dir);

    let mut tick = || {
        if monitor_alive(dir) {
            return;
        }
        let Ok(meta) = fs::metadata(&lp) else {
            return;
        };
        let key = (meta.len(), meta.modified().unwrap_or(UNIX_EPOCH), file_id(&meta));
        if last == Some(key) {
            return;
        }
        last = Some(key);

        let lines = read_log(dir);
        let done: HashSet<String> = lines
            .iter()
            .filter(|l| l.get("kind").and_then(Value::as_str) == Some("delivery"))
            .filter_map(|l| l.get("id").and_then(Value::as_str).map(String::from))
            .collect();

        for l in &lines {
            if l.get("from").and_then(Value::as_str) != Some("owner") {
                continue;
            }
            let Some(id) = l.get("id").and_then(Value::as_str) else {
                continue;
            };
            if done.contains(id) {
                continue;
            }
            let at = l.get("at").and_then(Value::as_i64).unwrap_or(0);
            if at < started - BACKLOG_MS {
                let _ = append_json(
                    &lp,
                    &json!({
                        "kind": "delivery",
                        "id": id,
                        "ok": false,
                        "error": "missed: no agent was listening when it was sent",
                        "at": now_ms(),
                    }),
                );
                continue;
            }
            let ok = deliver_one(dir, &cfg, l);
            eprintln!("{} {} {}", now_ms(), id, if ok { "delivered" } else { "failed" });
        }
    };

    tick();
    while !STOP.load(Ordering::SeqCst) {
        watcher.wait(FALLBACK_POLL_MS);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        tick();
    }
    0
}

fn format_relay_msg(l: &Value, name: &str, cfg: &Cfg) -> Option<String> {
    if l.get("from").and_then(Value::as_str) != Some("owner") {
        return None;
    }
    let id = l.get("id").and_then(Value::as_str)?;
    let page = l
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("?");
    let ctx = l
        .get("ctx")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" 〔页面上下文：{}〕", s.replace(['\r', '\n'], " ")))
        .unwrap_or_default();
    let voice = l
        .get("voice")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" 〔语音：{s}〕"))
        .unwrap_or_default();
    let text = l
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace("\r\n", " ⏎ ")
        .replace('\n', " ⏎ ");
    let note = cfg
        .relay_note
        .replace("{id}", id)
        .replace("{name}", name)
        .replace("{reply}", &cfg.reply_cmd);
    Some(format!("[liagent {id}] ({page}){ctx}{voice} {text}\n{note}"))
}

fn cmd_relay(dir: &Path, args: &[String]) -> i32 {
    let Some(target) = args.first() else {
        eprintln!("usage: liagent-rs relay <ay-keyword-or-pid> [name]");
        return 1;
    };
    let name = args.get(1).map(String::as_str).unwrap_or("agy");
    install_signal_handlers();

    let cfg = Cfg::from_env();
    let mut tail = LogTail::at_end(log_path(dir));
    println!("relaying chat → {target} ({name})");
    let _ = io::stdout().flush();

    let watcher = DirWatcher::new(dir);
    while !STOP.load(Ordering::SeqCst) {
        watcher.wait(FALLBACK_POLL_MS);
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        for l in tail.read_new() {
            let Some(msg) = format_relay_msg(&l, name, &cfg) else {
                continue;
            };
            let id = l.get("id").and_then(Value::as_str).unwrap_or("?");
            let out = Command::new("ay")
                .args(["send", target, &msg, "--raw", "--force"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output();
            match out {
                Ok(o) => {
                    let code = o.status.code().unwrap_or(-1);
                    let err_note = if code != 0 && code != 4 {
                        let s = String::from_utf8_lossy(&o.stderr);
                        format!(" {}", truncate_chars(s.trim(), 200))
                    } else {
                        String::new()
                    };
                    println!("{} {} → exit {}{}", now_ms(), id, code, err_note);
                }
                Err(e) => {
                    println!("{} {} → spawn error: {e}", now_ms(), id);
                }
            }
            let _ = io::stdout().flush();
        }
    }
    0
}

fn print_usage() {
    eprintln!(
        "liagent-rs — fast native CLI for liagent file-transport\n\n\
         Usage:\n  \
           liagent-rs [--dir <path>] <say|goto|reload|link|deliver|monitor|watch|relay> [args...]\n\n\
         Multi-call symlinks (say, goto, reload, link, deliver, monitor, watch, relay) are also supported.\n\
         Environment: LIAGENT_DIR (default: .liagent), LIAGENT_TO, LIAGENT_DRY=1,\n\
         LIAGENT_CHAT_LABEL, LIAGENT_REPLY_CMD, LIAGENT_RELAY_NOTE ({{id}} {{name}} {{reply}})"
    );
}

fn main() {
    let raw_args: Vec<String> = env::args().collect();
    let argv0 = Path::new(raw_args.first().map(String::as_str).unwrap_or("liagent-rs"))
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("liagent-rs");

    let mut explicit_dir: Option<String> = None;
    let mut idx = 1;
    let subcmd = match argv0 {
        "say" | "goto" | "reload" | "link" | "deliver" | "monitor" | "watch" | "relay" => {
            argv0.to_string()
        }
        _ => {
            if idx + 1 < raw_args.len() && raw_args[idx] == "--dir" {
                explicit_dir = Some(raw_args[idx + 1].clone());
                idx += 2;
            }
            if idx >= raw_args.len() {
                print_usage();
                process::exit(1);
            }
            let c = raw_args[idx].clone();
            idx += 1;
            c
        }
    };

    let dir = resolve_dir(explicit_dir);
    let rest = &raw_args[idx..];
    let code = match subcmd.as_str() {
        "say" => cmd_say(&dir, rest),
        "goto" => cmd_goto(&dir, rest),
        "reload" => cmd_reload(&dir, rest),
        "link" => cmd_link(&dir, rest),
        "deliver" => cmd_deliver(&dir, rest),
        "monitor" => cmd_monitor(&dir),
        "watch" => cmd_watch(&dir),
        "relay" => cmd_relay(&dir, rest),
        "-h" | "--help" | "help" => {
            print_usage();
            0
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            print_usage();
            1
        }
    };
    process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bcp47_validation() {
        assert!(is_valid_bcp47("fr-FR"));
        assert!(is_valid_bcp47("zh"));
        assert!(is_valid_bcp47("yue-HK"));
        assert!(!is_valid_bcp47("FR-fr"));
        assert!(!is_valid_bcp47("en-US-x"));
        assert!(!is_valid_bcp47(""));
    }

    #[test]
    fn path_and_url_validation() {
        assert!(is_valid_same_site_path("/dashboard/overview/"));
        assert!(!is_valid_same_site_path("//evil.com"));
        assert!(!is_valid_same_site_path("http://evil.com"));
        assert!(!is_valid_same_site_path("/"));

        assert!(is_valid_http_url("https://example.com/a?b=1"));
        assert!(is_valid_http_url("http://localhost:5000"));
        assert!(!is_valid_http_url("javascript:alert(1)"));
        assert!(!is_valid_http_url("https://a b"));
    }

    #[test]
    fn say_goto_reload_link_roundtrip() {
        let tmp = env::temp_dir().join(format!("liagent-rs-test-{}", new_id()));
        fs::create_dir_all(&tmp).unwrap();

        assert_eq!(
            cmd_say(
                &tmp,
                &[
                    "--as".into(),
                    "agy".into(),
                    "--lang".into(),
                    "zh-TW".into(),
                    "--speak".into(),
                    "你好".into(),
                    "hello!".into(),
                ]
            ),
            0
        );
        assert_eq!(cmd_goto(&tmp, &["/app/".into(), "test".into()]), 0);
        assert_eq!(cmd_reload(&tmp, &["shipped".into()]), 0);
        assert_eq!(
            cmd_link(&tmp, &["https://example.com".into(), "Example".into()]),
            0
        );

        let lines = read_log(&tmp);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["text"], "【agy】hello!");
        assert_eq!(lines[0]["speak"], "你好");
        assert_eq!(lines[0]["lang"], "zh-TW");
        assert_eq!(lines[1]["kind"], "goto");
        assert_eq!(lines[2]["kind"], "reload");

        let links = parse_jsonl(&fs::read_to_string(tmp.join("links.jsonl")).unwrap());
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["title"], "Example");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn delivery_text_includes_voice_and_spills_long() {
        let tmp = env::temp_dir().join(format!("liagent-rs-del-{}", new_id()));
        fs::create_dir_all(&tmp).unwrap();

        let short = json!({
            "id": "abc12345",
            "from": "owner",
            "label": "/app/overview/ Safari",
            "text": "hi",
            "voice": ".liagent/voices/test.wav",
            "ctx": "page ctx"
        });
        let s = format_delivery_text(&tmp, &Cfg::defaults(), &short);
        assert!(s.contains("the user wrote in the chat box (/app/overview/) — reply: liagent-rs say"));
        assert!(s.contains("[liagent abc12345]"));
        assert!(s.contains("〔页面上下文：page ctx〕"));
        assert!(s.contains("〔语音：.liagent/voices/test.wav〕"));

        let long_body = "x".repeat(1200);
        let long = json!({
            "id": "long1234",
            "from": "owner",
            "label": "/app/",
            "text": long_body,
        });
        let l = format_delivery_text(&tmp, &Cfg::defaults(), &long);
        assert!(l.contains("the whole message:"));
        assert!(tmp.join("inbox/long1234.txt").is_file());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn relay_formats_owner_with_voice_and_skips_agent() {
        let owner = json!({
            "id": "r1234567",
            "from": "owner",
            "label": "/app/ Mobile",
            "text": "line1\nline2",
            "voice": ".liagent/voices/a.wav"
        });
        let msg = format_relay_msg(&owner, "agent2", &Cfg::defaults()).unwrap();
        assert!(msg.contains("[liagent r1234567] (/app/) 〔语音：.liagent/voices/a.wav〕 line1 ⏎ line2"));
        assert!(msg.ends_with("answer with: liagent-rs say --as agent2 --speak \"…\" \"…\")"));
        let custom = Cfg {
            relay_note: "claim {id} first; reply: {reply} --as {name}".into(),
            reply_cmd: "bun say.ts".into(),
            ..Cfg::defaults()
        };
        let msg2 = format_relay_msg(&owner, "agent2", &custom).unwrap();
        assert!(msg2.ends_with("\nclaim r1234567 first; reply: bun say.ts --as agent2"));

        let agent = json!({"id": "a1", "from": "agent", "text": "reply"});
        assert!(format_relay_msg(&agent, "agent2", &Cfg::defaults()).is_none());
    }

    #[test]
    fn log_tail_bytes_partial_lines_truncate_and_replace() {
        let tmp = env::temp_dir().join(format!("liagent-rs-tail-{}", new_id()));
        fs::create_dir_all(&tmp).unwrap();
        let lp = tmp.join("chat.jsonl");
        fs::write(&lp, b"{\"id\":\"old\"}\n").unwrap();
        let mut t = LogTail::at_end(lp.clone());
        assert!(t.read_new().is_empty());

        // a line with an invalid UTF-8 byte (decoded lossily: 1 byte -> 3), then a partial line still being written
        let mut f = OpenOptions::new().append(true).open(&lp).unwrap();
        f.write_all(b"{\"id\":\"a\",\"text\":\"x\xffy\"}\n{\"id\":\"b\"").unwrap();
        let got = t.read_new();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["id"], "a");
        assert!(t.read_new().is_empty()); // "b" is not complete yet
        f.write_all(b",\"text\":\"\xe4\xbd\xa0\"}\n{\"id\":\"c\"}\n").unwrap();
        let got = t.read_new();
        assert_eq!(got.iter().map(|v| v["id"].as_str().unwrap()).collect::<Vec<_>>(), ["b", "c"]);
        assert_eq!(got[0]["text"], "你");
        assert_eq!(t.offset, fs::metadata(&lp).unwrap().len()); // byte offset, exactly at the end

        // truncated → from the start
        fs::write(&lp, b"{\"id\":\"d\"}\n").unwrap();
        assert_eq!(t.read_new()[0]["id"], "d");

        // replaced by a new, longer file (rename over it) → from the start, not from the old offset
        let other = tmp.join("chat.new");
        fs::write(&other, b"{\"id\":\"e\"}\n{\"id\":\"f\"}\n").unwrap();
        fs::rename(&other, &lp).unwrap();
        let got = t.read_new();
        assert_eq!(got.iter().map(|v| v["id"].as_str().unwrap()).collect::<Vec<_>>(), ["e", "f"]);

        let _ = fs::remove_dir_all(&tmp);
    }
}
