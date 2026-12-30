//! Transport-agnostic Streamable HTTP/1.1 MCP server + Cloudflare HTTPS Quick Tunnel manager.
//!
//! Shared cleanly between:
//! - `apps/effectcraft-android` (in-app background server wired directly to the live app UI thread)
//! - `apps/effectcraft-mcp` (standalone CLI/HTTP/stdio binary for Android, Termux, and desktop)
//!
//! Exposes **100% of EffectCraft's official `effectcraft_automation::McpServer` tool catalogue**
//! (`initialize`, `ping`, `tools/list`, `tools/call`, `resources/list`, `resources/read`,
//! `prompts/list`, including base64 PNG screenshots/renders and all UI/engine commands) with
//! **zero tool pruning or restrictions**.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use effectcraft_automation::{McpServer, tools};
use serde_json::{Value, json};

pub const DEFAULT_MCP_PORT: u16 = 9877;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const CLOUDFLARED_ARM64_URL: &str =
    "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64";

/// Optional extra tools registered by the host (e.g. Android's Rhai presets & Velato Lottie check).
pub type ExtraToolsFn = Arc<dyn Fn(&str, &Value) -> Option<Result<Value, String>> + Send + Sync>;

/// Optional extra tool descriptor list injected into `tools/list`.
pub type ExtraDescriptorsFn = Arc<dyn Fn() -> Vec<Value> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpMode {
    Local,
    OnlineHttps,
}

impl McpMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::OnlineHttps => "online_https",
        }
    }
}

#[derive(Clone, Debug)]
pub struct McpStatus {
    pub running: bool,
    pub mode: McpMode,
    pub port: u16,
    pub token: String,
    pub require_auth: bool,
    pub local_url: String,
    pub public_url: Option<String>,
    pub tools_count: usize,
    pub requests_served: u64,
    pub state_label: String,
    pub last_error: Option<String>,
}

impl Default for McpStatus {
    fn default() -> Self {
        Self {
            running: false,
            mode: McpMode::Local,
            port: DEFAULT_MCP_PORT,
            token: String::new(),
            require_auth: true,
            local_url: format!("http://127.0.0.1:{DEFAULT_MCP_PORT}/mcp"),
            public_url: None,
            tools_count: 0,
            requests_served: 0,
            state_label: "Stopped".to_owned(),
            last_error: None,
        }
    }
}

impl McpStatus {
    /// Returns a ready-to-paste MCP client configuration snippet (REA / Antigravity / Claude / Cursor).
    pub fn client_config_json(&self) -> String {
        let url = self.public_url.as_deref().unwrap_or(&self.local_url);
        let entry = if self.require_auth && !self.token.is_empty() {
            json!({
                "mcpServers": {
                    "effectcraft": {
                        "url": url,
                        "headers": {
                            "Authorization": format!("Bearer {}", self.token)
                        }
                    }
                }
            })
        } else {
            json!({
                "mcpServers": {
                    "effectcraft": {
                        "url": url
                    }
                }
            })
        };
        serde_json::to_string_pretty(&entry).unwrap_or_default()
    }
}

struct SharedState {
    status: Mutex<McpStatus>,
    running: AtomicBool,
    requests: AtomicU64,
    tunnel_child: Mutex<Option<Child>>,
    started_at: Instant,
    server: Mutex<McpServer>,
    extra_descriptors: Option<ExtraDescriptorsFn>,
    extra_handler: Option<ExtraToolsFn>,
    keepalive_flag: Option<PathBuf>,
}

/// Running handle for the background HTTP MCP server (and optional Cloudflare HTTPS tunnel).
pub struct McpServerHandle {
    shared: Arc<SharedState>,
    port: u16,
}

impl McpServerHandle {
    pub fn status(&self) -> McpStatus {
        let mut s = self.shared.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        s.running = self.shared.running.load(Ordering::Acquire);
        s.requests_served = self.shared.requests.load(Ordering::Relaxed);
        s
    }

    pub fn stop(&self) {
        self.shared.running.store(false, Ordering::Release);
        // Wake blocked `listener.accept()`.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(mut child) = self.shared.tunnel_child.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(flag) = &self.shared.keepalive_flag {
            let _ = std::fs::remove_file(flag);
        }
        let mut st = self.shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.running = false;
        st.public_url = None;
        st.state_label = "Stopped".to_owned();
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct ServerOptions {
    pub port: u16,
    pub mode: McpMode,
    pub token: Option<String>,
    pub require_auth: bool,
    pub native_lib_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub keepalive_flag: Option<PathBuf>,
    pub extra_descriptors: Option<ExtraDescriptorsFn>,
    pub extra_handler: Option<ExtraToolsFn>,
}

/// Generates a strong random Bearer token using `/dev/urandom` with zero extra crate deps.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 24];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        let mut out = String::with_capacity(7 + bytes.len() * 2);
        out.push_str("ec_mcp_");
        for b in bytes {
            out.push_str(&format!("{b:02x}"));
        }
        return out;
    }
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let pid = u128::from(std::process::id());
    format!("ec_mcp_{:032x}{:016x}", nanos, pid ^ 0x9e37_79b9_7f4a_7c15)
}

/// Starts the background HTTP/1.1 MCP server (and optional Cloudflare HTTPS tunnel).
pub fn start_server(server: McpServer, opts: ServerOptions) -> Result<McpServerHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .map_err(|e| format!("failed to bind 127.0.0.1:{}: {e}", opts.port))?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(opts.port);
    let token = opts.token.unwrap_or_else(generate_token);
    let local_url = format!("http://127.0.0.1:{actual_port}/mcp");

    let mut tools_count = tools::available(true).count();
    if let Some(extra) = &opts.extra_descriptors {
        tools_count += extra().len();
    }

    let initial_label = match opts.mode {
        McpMode::Local => "Local MCP Ready".to_owned(),
        McpMode::OnlineHttps => "Starting HTTPS Tunnel…".to_owned(),
    };

    if let Some(flag) = &opts.keepalive_flag {
        if let Some(parent) = flag.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(flag, b"1");
    }

    let shared = Arc::new(SharedState {
        status: Mutex::new(McpStatus {
            running: true,
            mode: opts.mode.clone(),
            port: actual_port,
            token: token.clone(),
            require_auth: opts.require_auth,
            local_url: local_url.clone(),
            public_url: None,
            tools_count,
            requests_served: 0,
            state_label: initial_label,
            last_error: None,
        }),
        running: AtomicBool::new(true),
        requests: AtomicU64::new(0),
        tunnel_child: Mutex::new(None),
        started_at: Instant::now(),
        server: Mutex::new(server),
        extra_descriptors: opts.extra_descriptors,
        extra_handler: opts.extra_handler,
        keepalive_flag: opts.keepalive_flag,
    });

    let accept_shared = Arc::clone(&shared);
    thread::Builder::new()
        .name("ec-mcp-http".into())
        .spawn(move || accept_loop(listener, accept_shared))
        .map_err(|e| format!("failed to spawn MCP HTTP thread: {e}"))?;

    if opts.mode == McpMode::OnlineHttps {
        let tunnel_shared = Arc::clone(&shared);
        let native_lib_dir = opts.native_lib_dir;
        let data_dir = opts.data_dir;
        thread::Builder::new()
            .name("ec-mcp-tunnel".into())
            .spawn(move || run_tunnel_worker(tunnel_shared, actual_port, native_lib_dir, data_dir))
            .map_err(|e| format!("failed to spawn HTTPS tunnel thread: {e}"))?;
    }

    Ok(McpServerHandle { shared, port: actual_port })
}

fn accept_loop(listener: TcpListener, shared: Arc<SharedState>) {
    for stream in listener.incoming() {
        if !shared.running.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = stream else { continue };
        if !shared.running.load(Ordering::Acquire) {
            break;
        }
        let st = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("ec-mcp-conn".into())
            .spawn(move || handle_connection(stream, st));
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_query_param<'a>(target: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = target.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

fn is_authorized(shared: &SharedState, target: &str, auth_header: Option<&str>) -> bool {
    let (require_auth, token) = {
        let st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        (st.require_auth, st.token.clone())
    };
    if !require_auth || token.is_empty() {
        return true;
    }
    if let Some(h) = auth_header {
        let supplied = h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")).unwrap_or(h).trim();
        if constant_time_eq(supplied.as_bytes(), token.as_bytes()) {
            return true;
        }
    }
    if let Some(q) = extract_query_param(target, "token")
        && constant_time_eq(q.trim().as_bytes(), token.as_bytes())
    {
        return true;
    }
    false
}

fn write_http(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Authorization, Mcp-Session-Id\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line).ok()? == 0 {
            return None;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let len = usize::from_str_radix(hex, 16).ok()?;
        if len == 0 {
            let mut end = String::new();
            let _ = reader.read_line(&mut end);
            break;
        }
        if out.len().saturating_add(len) > MAX_HTTP_BODY_BYTES {
            return None;
        }
        let mut chunk = vec![0u8; len];
        reader.read_exact(&mut chunk).ok()?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Some(out)
}

fn handle_connection(mut stream: TcpStream, shared: Arc<SharedState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(read_stream);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok().unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let path = target.split('?').next().unwrap_or("/");

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    let mut auth_header: Option<String> = None;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => content_length = val.parse::<usize>().ok(),
                "transfer-encoding" if val.to_ascii_lowercase().contains("chunked") => chunked = true,
                "authorization" => auth_header = Some(val.to_owned()),
                _ => {}
            }
        }
    }

    if method == "OPTIONS" {
        write_http(&mut stream, "204 No Content", "text/plain", b"");
        return;
    }

    if path == "/health" && method == "GET" {
        let st = shared.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let body = json!({
            "ok": true,
            "running": shared.running.load(Ordering::Acquire),
            "mode": st.mode.as_str(),
            "port": st.port,
            "local_url": st.local_url,
            "public_url": st.public_url,
            "tools_count": st.tools_count,
            "requests_served": shared.requests.load(Ordering::Relaxed),
            "uptime_s": shared.started_at.elapsed().as_secs(),
            "auth_required": st.require_auth,
            "state": st.state_label,
        });
        write_http(&mut stream, "200 OK", "application/json", body.to_string().as_bytes());
        return;
    }

    if (path == "/" || path == "/mcp") && method == "GET" {
        let st = shared.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let body = json!({
            "name": "effectcraft-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "transport": "streamable-http",
            "endpoint": "/mcp",
            "local_url": st.local_url,
            "public_url": st.public_url,
            "auth_required": st.require_auth,
            "tools_count": st.tools_count,
            "usage": "POST JSON-RPC 2.0 MCP messages (initialize, tools/list, tools/call, resources/list, resources/read) to /mcp",
        });
        write_http(&mut stream, "200 OK", "application/json", body.to_string().as_bytes());
        return;
    }

    if method != "POST" || (path != "/mcp" && path != "/") {
        write_http(&mut stream, "404 Not Found", "application/json", br#"{"error":"not found"}"#);
        return;
    }

    if !is_authorized(&shared, target, auth_header.as_deref()) {
        write_http(
            &mut stream,
            "401 Unauthorized",
            "application/json",
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"unauthorized: pass Authorization: Bearer <token> or ?token=<token>"}}"#,
        );
        return;
    }

    let body = if chunked {
        match read_chunked_body(&mut reader) {
            Some(b) => b,
            None => {
                write_http(&mut stream, "400 Bad Request", "application/json", br#"{"error":"invalid chunked body"}"#);
                return;
            }
        }
    } else {
        let len = content_length.unwrap_or(0);
        if len > MAX_HTTP_BODY_BYTES {
            write_http(&mut stream, "413 Payload Too Large", "application/json", br#"{"error":"request body too large"}"#);
            return;
        }
        let mut buf = vec![0u8; len];
        if len > 0 && reader.read_exact(&mut buf).is_err() {
            write_http(&mut stream, "400 Bad Request", "application/json", br#"{"error":"truncated body"}"#);
            return;
        }
        buf
    };

    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let err = json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32700, "message": format!("parse error: {e}")}});
            write_http(&mut stream, "400 Bad Request", "application/json", err.to_string().as_bytes());
            return;
        }
    };

    shared.requests.fetch_add(1, Ordering::Relaxed);
    match dispatch_rpc(&shared, &msg) {
        Some(reply) => write_http(&mut stream, "200 OK", "application/json", reply.to_string().as_bytes()),
        None => write_http(&mut stream, "202 Accepted", "application/json", b""),
    }
}

fn dispatch_rpc(shared: &SharedState, msg: &Value) -> Option<Value> {
    if let Some(arr) = msg.as_array() {
        let mut replies = Vec::new();
        for item in arr {
            if let Some(r) = dispatch_single(shared, item) {
                replies.push(r);
            }
        }
        return if replies.is_empty() { None } else { Some(Value::Array(replies)) };
    }
    dispatch_single(shared, msg)
}

fn dispatch_single(shared: &SharedState, msg: &Value) -> Option<Value> {
    let rpc_method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned();

    // Intercept `tools/call` for host-registered extra mobile tools (Rhai presets, Velato Lottie).
    if rpc_method == "tools/call"
        && let Some(handler) = &shared.extra_handler
        && let Some(params) = msg.get("params")
        && let Some(name) = params.get("name").and_then(Value::as_str)
    {
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        if let Some(res) = handler(name, &args) {
            let id = id?;
            let result = match res {
                Ok(v) => json!({"content": [{"type": "text", "text": v.to_string()}], "isError": false}),
                Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
            };
            return Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }
    }

    let mut reply = shared.server.lock().unwrap_or_else(PoisonError::into_inner).handle(msg)?;

    // Append host extra tool descriptors seamlessly onto `tools/list`.
    if rpc_method == "tools/list"
        && let Some(extra_fn) = &shared.extra_descriptors
        && let Some(list) = reply.pointer_mut("/result/tools").and_then(Value::as_array_mut)
    {
        list.extend(extra_fn());
    }

    Some(reply)
}

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn locate_cloudflared(native_lib_dir: Option<&Path>, data_dir: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = native_lib_dir {
        candidates.push(dir.join("libcloudflared.so"));
        candidates.push(dir.join("cloudflared"));
    }
    if let Some(dir) = data_dir {
        candidates.push(dir.join("bin").join("cloudflared"));
    }
    candidates.push(PathBuf::from("/data/user/0/com.agy/files/usr/bin/cloudflared"));
    if let Ok(path_env) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_env) {
            candidates.push(p.join("cloudflared"));
        }
    }
    candidates.into_iter().find(|p| is_executable_file(p))
}

fn try_download_cloudflared(data_dir: &Path) -> Result<PathBuf, String> {
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).map_err(|e| format!("cannot create {}: {e}", bin_dir.display()))?;
    let dest = bin_dir.join("cloudflared");
    let tmp = bin_dir.join("cloudflared.tmp");

    let status = Command::new("curl")
        .args(["-fsSL", "-o"])
        .arg(&tmp)
        .arg(CLOUDFLARED_ARM64_URL)
        .status()
        .map_err(|e| format!("could not launch curl to fetch cloudflared: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cloudflared download failed (exit {status})"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| format!("rename cloudflared failed: {e}"))?;
    Ok(dest)
}

fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '|' | '"' | '\'' | ')' | ']'))
        .unwrap_or(rest.len());
    let candidate = &rest[..end];
    if candidate.contains(".trycloudflare.com") {
        Some(candidate.trim_end_matches('/').to_owned())
    } else {
        None
    }
}

fn run_tunnel_worker(
    shared: Arc<SharedState>,
    port: u16,
    native_lib_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
) {
    let binary = match locate_cloudflared(native_lib_dir.as_deref(), data_dir.as_deref()) {
        Some(p) => p,
        None => {
            if let Some(dir) = &data_dir {
                {
                    let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.state_label = "Downloading cloudflared…".to_owned();
                }
                match try_download_cloudflared(dir) {
                    Ok(p) => p,
                    Err(err) => {
                        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                        st.state_label = "Local Ready (Tunnel Missing)".to_owned();
                        st.last_error = Some(err);
                        return;
                    }
                }
            } else {
                let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                st.state_label = "Local Ready (No cloudflared)".to_owned();
                st.last_error = Some("cloudflared binary not found in nativeLibraryDir or PATH".to_owned());
                return;
            }
        }
    };

    let mut child = match Command::new(&binary)
        .args(["tunnel", "--no-autoupdate", "--url"])
        .arg(format!("http://127.0.0.1:{port}"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
            st.state_label = "Local Ready (Tunnel Failed)".to_owned();
            st.last_error = Some(format!("failed to start {}: {err}", binary.display()));
            return;
        }
    };

    let stderr = child.stderr.take();
    *shared.tunnel_child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);

    if let Some(err_stream) = stderr {
        let reader = BufReader::new(err_stream);
        for line in reader.lines().map_while(Result::ok) {
            if !shared.running.load(Ordering::Acquire) {
                break;
            }
            if let Some(base_url) = extract_trycloudflare_url(&line) {
                let mcp_url = format!("{base_url}/mcp");
                let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                st.public_url = Some(mcp_url);
                st.state_label = "Online HTTPS Ready".to_owned();
                st.last_error = None;
            }
        }
    }

    if shared.running.load(Ordering::Acquire) {
        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        if st.public_url.is_none() && st.last_error.is_none() {
            st.state_label = "Local Ready (Tunnel Exited)".to_owned();
            st.last_error = Some("cloudflared exited before assigning an HTTPS URL".to_owned());
        }
    }
}
