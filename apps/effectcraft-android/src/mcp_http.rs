//! Transport-agnostic Streamable HTTP/1.1 MCP server + Cloudflare HTTPS Quick Tunnel manager.
//!
//! Fixes & features (build 6):
//! - **Strict `trycloudflare.com` parser**: never mistakes `https://api.trycloudflare.com/tunnel`
//!   for the real tunnel URL; uses `--protocol http2` so tunnels connect reliably on mobile NATs.
//! - **Full MCP Streamable HTTP compliance (`2025-06-18` / `2025-03-26`)**: `Mcp-Session-Id`,
//!   `DELETE /mcp`, proper `GET /mcp` handling (`405` for SSE probe per spec so Gemini/Claude/
//!   ChatGPT never hang), `202 Accepted` for notifications, and clean CORS.
//! - **1-URL remote auth for Gemini / Claude / ChatGPT / REA**: supports **all 3** seamlessly:
//!   1. Secret path URL: `https://<tunnel>.trycloudflare.com/mcp/<token>` (paste ONE URL!)
//!   2. Query param URL: `https://<tunnel>.trycloudflare.com/mcp?token=<token>`
//!   3. Header: `Authorization: Bearer <token>` (or optional No-Auth mode)
//! - **ALL 771+ EffectCraft engine commands exposed as first-class MCP tools (`cmd_*`)**
//!   on top of the 36 curated official tools and mobile Rhai/Velato tools — **~810 real tools**
//!   callable directly with **zero pruning or restrictions**!

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use effectcraft_automation::{McpServer, tools};
use serde_json::{Value, json};

pub const DEFAULT_MCP_PORT: u16 = 9877;
/// Permanent Cloudflare Workers + Durable Objects MCP relay (100k req/day free, Hibernatable WebSockets).
pub const DEFAULT_CLOUD_RELAY_URL: &str = "https://mcp.effectcraft-mcp.workers.dev";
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TunnelProvider {
    /// Permanent Cloudflare Workers + Durable Objects WebSocket relay (`mcp.effectcraft-mcp.workers.dev`).
    CloudRelay,
    /// Tries Cloud Relay -> Pinggy -> localhost.run -> Serveo -> Cloudflare Quick automatically.
    Auto,
    /// Pinggy (`a.pinggy.io:443`) — zero account, instant (3–6s), verified HTTP 200 JSON-RPC.
    Pinggy,
    /// localhost.run (`*.lhr.life`) — zero account SSH reverse tunnel.
    LocalhostRun,
    /// Serveo (`*.serveousercontent.com`) — zero account, optional custom subdomain.
    Serveo,
    /// Cloudflare Quick Tunnel (`*.trycloudflare.com`) — Android-DNS-patched `cloudflared`.
    CloudflareQuick,
    /// Cloudflare Named Tunnel (`cloudflared tunnel run --token <tok>`) — permanent custom domain.
    CloudflareNamed,
}

impl TunnelProvider {
    pub const ALL: [Self; 7] = [
        Self::CloudRelay,
        Self::Auto,
        Self::Pinggy,
        Self::LocalhostRun,
        Self::Serveo,
        Self::CloudflareQuick,
        Self::CloudflareNamed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CloudRelay => "cloud-relay",
            Self::Auto => "auto",
            Self::Pinggy => "pinggy",
            Self::LocalhostRun => "localhost-run",
            Self::Serveo => "serveo",
            Self::CloudflareQuick => "cf-quick",
            Self::CloudflareNamed => "cf-named",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::CloudRelay => "Cloud Relay",
            Self::Auto => "Auto",
            Self::Pinggy => "Pinggy",
            Self::LocalhostRun => "localhost.run",
            Self::Serveo => "Serveo",
            Self::CloudflareQuick => "CF Quick",
            Self::CloudflareNamed => "CF Named",
        }
    }

    pub fn button_label(self) -> &'static str {
        match self {
            Self::CloudRelay => "☁ Cloud Relay ★",
            Self::Auto => "Auto",
            Self::Pinggy => "Pinggy ⚡",
            Self::LocalhostRun => "localhost.run",
            Self::Serveo => "Serveo",
            Self::CloudflareQuick => "CF Quick",
            Self::CloudflareNamed => "CF Named",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cloud-relay" | "relay" | "cloud" | "workers" => Some(Self::CloudRelay),
            "auto" => Some(Self::Auto),
            "pinggy" => Some(Self::Pinggy),
            "localhost-run" | "localhostrun" | "lhr" => Some(Self::LocalhostRun),
            "serveo" => Some(Self::Serveo),
            "cf-quick" | "cf" | "cloudflare" | "cloudflare-quick" => Some(Self::CloudflareQuick),
            "cf-named" | "cloudflare-named" | "named" => Some(Self::CloudflareNamed),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct McpStatus {
    pub running: bool,
    pub mode: McpMode,
    pub provider: TunnelProvider,
    pub active_provider: Option<String>,
    pub port: u16,
    pub token: String,
    pub require_auth: bool,
    pub local_url: String,
    pub public_base_url: Option<String>,
    pub public_url: Option<String>,
    pub tools_count: usize,
    pub engine_commands_count: usize,
    pub requests_served: u64,
    pub state_label: String,
    pub last_error: Option<String>,
}

impl Default for McpStatus {
    fn default() -> Self {
        Self {
            running: false,
            mode: McpMode::Local,
            provider: TunnelProvider::CloudRelay,
            active_provider: None,
            port: DEFAULT_MCP_PORT,
            token: String::new(),
            require_auth: true,
            local_url: format!("http://127.0.0.1:{DEFAULT_MCP_PORT}/mcp"),
            public_base_url: None,
            public_url: None,
            tools_count: 0,
            engine_commands_count: 0,
            requests_served: 0,
            state_label: "Stopped".to_owned(),
            last_error: None,
        }
    }
}

impl McpStatus {
    /// One-paste endpoint URL (includes secret path token when auth is enabled OR when using
    /// the shared multi-tenant Cloud Relay, so Gemini / Claude / ChatGPT connect with ONE URL).
    pub fn best_paste_url(&self) -> String {
        if let Some(base) = &self.public_base_url {
            let needs_token = (self.require_auth
                || self.active_provider.as_deref() == Some("Cloud Relay"))
                && !self.token.is_empty();
            if needs_token {
                format!("{base}/mcp/{}", self.token)
            } else {
                format!("{base}/mcp")
            }
        } else if self.require_auth && !self.token.is_empty() {
            format!("{}/{}", self.local_url.trim_end_matches('/'), self.token)
        } else {
            self.local_url.clone()
        }
    }

    /// Ready-to-paste MCP client configuration snippet (REA / Antigravity / Claude / Cursor).
    pub fn client_config_json(&self) -> String {
        let base_url = self
            .public_url
            .as_deref()
            .unwrap_or(&self.local_url);
        let entry = if self.require_auth && !self.token.is_empty() {
            json!({
                "mcpServers": {
                    "effectcraft": {
                        "url": base_url,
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
                        "url": base_url
                    }
                }
            })
        };
        serde_json::to_string_pretty(&entry).unwrap_or_default()
    }
}

struct CommandCatalog {
    descriptors: Vec<Value>,
    tool_to_cmd_id: HashMap<String, String>,
}

struct SharedState {
    status: Mutex<McpStatus>,
    running: AtomicBool,
    requests: AtomicU64,
    session_id: String,
    tunnel_child: Mutex<Option<Child>>,
    started_at: Instant,
    server: Mutex<McpServer>,
    commands: Mutex<CommandCatalog>,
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

    /// Live-updates auth enforcement on a running server so toggling `Require Auth` takes effect immediately.
    pub fn set_require_auth(&self, require_auth: bool) {
        let mut st = self.shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.require_auth = require_auth;
    }

    pub fn stop(&self) {
        self.shared.running.store(false, Ordering::Release);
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
        st.active_provider = None;
        st.public_base_url = None;
        st.public_url = None;
        st.state_label = "Stopped".to_owned();
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Debug, Default)]
pub struct TunnelConfig {
    pub provider: Option<TunnelProvider>,
    pub relay_url: String,
    pub tunnel_token: String,
    pub public_url_override: String,
    pub subdomain: String,
}

pub struct ServerOptions {
    pub port: u16,
    pub mode: McpMode,
    pub tunnel: TunnelConfig,
    pub token: Option<String>,
    pub require_auth: bool,
    pub native_lib_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub keepalive_flag: Option<PathBuf>,
    pub preload_catalog: bool,
    pub extra_descriptors: Option<ExtraDescriptorsFn>,
    pub extra_handler: Option<ExtraToolsFn>,
}

/// Loads a persistent token from `<dir>/cloud_token.txt` (creating one on first run)
/// so the user's permanent Cloud Relay HTTPS URL never changes across app restarts.
pub fn load_or_create_persistent_token(dir: &Path) -> String {
    let path = dir.join("cloud_token.txt");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 {
            return trimmed.to_owned();
        }
    }
    let tok = generate_token();
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(&path, tok.as_bytes());
    tok
}

/// Generates a strong random token using `/dev/urandom` with zero extra crate deps.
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

fn sanitize_tool_name(raw_id: &str, used: &mut HashSet<String>) -> String {
    let mut name = String::with_capacity(4 + raw_id.len());
    name.push_str("cmd_");
    for ch in raw_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            name.push(ch);
        } else {
            name.push('_');
        }
    }
    // Keep MCP tool names <= 64 chars for strict LLM provider compatibility (Gemini / OpenAI / Claude).
    if name.len() > 64 {
        name.truncate(60);
    }
    let base = name.clone();
    let mut n = 2usize;
    while !used.insert(name.clone()) {
        let suffix = format!("_{n}");
        let keep = 64usize.saturating_sub(suffix.len());
        name = format!("{}{}", &base[..base.len().min(keep)], suffix);
        n += 1;
    }
    name
}

fn load_command_catalog(server: &mut McpServer) -> CommandCatalog {
    let mut descriptors = Vec::new();
    let mut tool_to_cmd_id = HashMap::new();
    let mut used = HashSet::new();

    // Reserve official curated tool names so `cmd_*` never collides.
    for t in tools::available(true) {
        used.insert(t.name.to_owned());
    }

    let req = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "tools/call",
        "params": {"name": "command_list", "arguments": {}}
    });
    let Some(reply) = server.handle(&req) else {
        return CommandCatalog { descriptors, tool_to_cmd_id };
    };
    let Some(text) = reply.pointer("/result/content/0/text").and_then(Value::as_str) else {
        return CommandCatalog { descriptors, tool_to_cmd_id };
    };
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(_) => return CommandCatalog { descriptors, tool_to_cmd_id },
    };
    let Some(arr) = parsed.as_array().or_else(|| parsed.get("commands").and_then(Value::as_array)) else {
        return CommandCatalog { descriptors, tool_to_cmd_id };
    };

    for cmd in arr {
        let Some(cmd_id) = cmd.get("id").and_then(Value::as_str) else {
            continue;
        };
        let label = cmd.get("label").and_then(Value::as_str).unwrap_or(cmd_id);
        let mut desc = label.to_owned();
        if let Some(menu) = cmd.get("menu").and_then(Value::as_array) {
            let path: Vec<&str> = menu.iter().filter_map(Value::as_str).collect();
            if !path.is_empty() {
                desc.push_str(&format!(" [{}]", path.join(" > ")));
            }
        }
        if let Some(shortcut) = cmd.get("shortcut").and_then(Value::as_str) {
            desc.push_str(&format!(" ({shortcut})"));
        }
        if let Some(params) = cmd.get("params").and_then(Value::as_str) {
            desc.push_str(&format!(" — params: {params}"));
        }
        desc.push_str(&format!(" [engine command `{cmd_id}`]"));

        let tool_name = sanitize_tool_name(cmd_id, &mut used);
        descriptors.push(json!({
            "name": tool_name,
            "title": label,
            "description": desc,
            "inputSchema": {
                "type": "object",
                "additionalProperties": true
            }
        }));
        tool_to_cmd_id.insert(tool_name, cmd_id.to_owned());
    }

    CommandCatalog { descriptors, tool_to_cmd_id }
}

/// Starts the background HTTP/1.1 MCP server (and optional Cloudflare HTTPS tunnel).
pub fn start_server(mut server: McpServer, opts: ServerOptions) -> Result<McpServerHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", opts.port))
        .map_err(|e| format!("failed to bind 127.0.0.1:{}: {e}", opts.port))?;
    let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(opts.port);
    let token = opts.token.unwrap_or_else(generate_token);
    let session_id = generate_token();
    let local_url = format!("http://127.0.0.1:{actual_port}/mcp");

    let catalog = if opts.preload_catalog {
        load_command_catalog(&mut server)
    } else {
        CommandCatalog { descriptors: Vec::new(), tool_to_cmd_id: HashMap::new() }
    };
    let engine_commands_count = catalog.descriptors.len();
    let extra_count = opts.extra_descriptors.as_ref().map_or(0, |f| f().len());
    let tools_count = tools::available(true).count() + extra_count + engine_commands_count;

    let provider = opts.tunnel.provider.unwrap_or(TunnelProvider::CloudRelay);
    let initial_label = match opts.mode {
        McpMode::Local => "Local MCP Ready".to_owned(),
        McpMode::OnlineHttps => format!("Connecting via {}…", provider.short_label()),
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
            provider,
            active_provider: None,
            port: actual_port,
            token,
            require_auth: opts.require_auth,
            local_url,
            public_base_url: None,
            public_url: None,
            tools_count,
            engine_commands_count,
            requests_served: 0,
            state_label: initial_label,
            last_error: None,
        }),
        running: AtomicBool::new(true),
        requests: AtomicU64::new(0),
        session_id,
        tunnel_child: Mutex::new(None),
        started_at: Instant::now(),
        server: Mutex::new(server),
        commands: Mutex::new(catalog),
        extra_descriptors: opts.extra_descriptors,
        extra_handler: opts.extra_handler,
        keepalive_flag: opts.keepalive_flag,
    });

    let accept_shared = Arc::clone(&shared);
    thread::Builder::new()
        .name("ec-mcp-http".into())
        .spawn(move || accept_loop(listener, accept_shared))
        .map_err(|e| format!("failed to spawn MCP HTTP thread: {e}"))?;

    if !opts.preload_catalog {
        let cat_shared = Arc::clone(&shared);
        let _ = thread::Builder::new()
            .name("ec-mcp-catalog".into())
            .spawn(move || {
                thread::sleep(Duration::from_millis(250));
                ensure_catalog_loaded(&cat_shared);
            });
    }

    if opts.mode == McpMode::OnlineHttps {
        let tunnel_shared = Arc::clone(&shared);
        let native_lib_dir = opts.native_lib_dir;
        let data_dir = opts.data_dir;
        let tunnel_cfg = opts.tunnel;
        thread::Builder::new()
            .name("ec-mcp-tunnel".into())
            .spawn(move || run_tunnel_worker(tunnel_shared, actual_port, tunnel_cfg, native_lib_dir, data_dir))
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

/// Checks auth against:
/// 1. `Authorization: Bearer <token>` header
/// 2. `?token=<token>` query param
/// 3. Secret path segment `/mcp/<token>` (lets Gemini/Claude/ChatGPT paste ONE URL!)
fn is_authorized(shared: &SharedState, path: &str, target: &str, auth_header: Option<&str>) -> bool {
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
    if let Some(path_tok) = path.strip_prefix("/mcp/")
        && constant_time_eq(path_tok.trim_end_matches('/').as_bytes(), token.as_bytes())
    {
        return true;
    }
    false
}

fn is_mcp_path(path: &str) -> bool {
    path == "/mcp" || path == "/" || path.starts_with("/mcp/")
}

fn write_http(stream: &mut TcpStream, status: &str, content_type: &str, session_id: Option<&str>, body: &[u8]) {
    let sess_hdr = match session_id {
        Some(id) => format!("Mcp-Session-Id: {id}\r\n"),
        None => String::new(),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         {sess_hdr}\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type, Accept, Authorization, Mcp-Session-Id, Last-Event-ID\r\n\
         Access-Control-Expose-Headers: Mcp-Session-Id\r\n\
         Cache-Control: no-store\r\n\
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
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(60)));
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
    let mut accept_header = String::new();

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
                "accept" => accept_header = val.to_ascii_lowercase(),
                _ => {}
            }
        }
    }

    if method == "OPTIONS" {
        write_http(&mut stream, "204 No Content", "text/plain", Some(&shared.session_id), b"");
        return;
    }

    if path == "/health" && method == "GET" {
        let st = shared.status.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let body = json!({
            "ok": true,
            "running": shared.running.load(Ordering::Acquire),
            "mode": st.mode.as_str(),
            "provider": st.provider.as_str(),
            "active_provider": st.active_provider,
            "port": st.port,
            "local_url": st.local_url,
            "public_url": st.public_url,
            "tools_count": st.tools_count,
            "engine_commands_count": st.engine_commands_count,
            "requests_served": shared.requests.load(Ordering::Relaxed),
            "uptime_s": shared.started_at.elapsed().as_secs(),
            "auth_required": st.require_auth,
            "state": st.state_label,
        });
        write_http(&mut stream, "200 OK", "application/json; charset=utf-8", None, body.to_string().as_bytes());
        return;
    }

    if !is_mcp_path(path) {
        write_http(&mut stream, "404 Not Found", "application/json; charset=utf-8", None, br#"{"error":"not found"}"#);
        return;
    }

    if method == "DELETE" {
        write_http(&mut stream, "204 No Content", "text/plain", Some(&shared.session_id), b"");
        return;
    }

    if method == "GET" {
        // Per MCP Streamable HTTP spec (2025-03-26+): return 405 for SSE GET probes when the
        // server does not emit unsolicited server->client SSE events so Gemini/Claude proceed
        // cleanly to POST JSON-RPC without hanging.
        if accept_header.contains("text/event-stream") && !accept_header.contains("application/json") {
            let hdr = "HTTP/1.1 405 Method Not Allowed\r\nAllow: POST, DELETE, OPTIONS\r\nContent-Length: 0\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.flush();
            return;
        }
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
            "engine_commands_count": st.engine_commands_count,
            "protocolVersions": ["2025-06-18", "2025-03-26", "2024-11-05"],
        });
        write_http(&mut stream, "200 OK", "application/json; charset=utf-8", Some(&shared.session_id), body.to_string().as_bytes());
        return;
    }

    if method != "POST" {
        write_http(&mut stream, "405 Method Not Allowed", "application/json; charset=utf-8", None, br#"{"error":"method not allowed"}"#);
        return;
    }

    if !is_authorized(&shared, path, target, auth_header.as_deref()) {
        write_http(
            &mut stream,
            "401 Unauthorized",
            "application/json; charset=utf-8",
            None,
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32001,"message":"unauthorized: use secret URL /mcp/<token>, ?token=<token>, or Authorization: Bearer <token>"}}"#,
        );
        return;
    }

    let body = if chunked {
        match read_chunked_body(&mut reader) {
            Some(b) => b,
            None => {
                write_http(&mut stream, "400 Bad Request", "application/json; charset=utf-8", None, br#"{"error":"invalid chunked body"}"#);
                return;
            }
        }
    } else {
        let len = content_length.unwrap_or(0);
        if len > MAX_HTTP_BODY_BYTES {
            write_http(&mut stream, "413 Payload Too Large", "application/json; charset=utf-8", None, br#"{"error":"request body too large"}"#);
            return;
        }
        let mut buf = vec![0u8; len];
        if len > 0 && reader.read_exact(&mut buf).is_err() {
            write_http(&mut stream, "400 Bad Request", "application/json; charset=utf-8", None, br#"{"error":"truncated body"}"#);
            return;
        }
        buf
    };

    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let err = json!({"jsonrpc": "2.0", "id": Value::Null, "error": {"code": -32700, "message": format!("parse error: {e}")}});
            write_http(&mut stream, "400 Bad Request", "application/json; charset=utf-8", None, err.to_string().as_bytes());
            return;
        }
    };

    let want_full = extract_query_param(target, "full") == Some("1");
    shared.requests.fetch_add(1, Ordering::Relaxed);
    match dispatch_rpc(&shared, &msg, want_full) {
        Some(reply) => write_http(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            Some(&shared.session_id),
            reply.to_string().as_bytes(),
        ),
        None => write_http(&mut stream, "202 Accepted", "application/json; charset=utf-8", Some(&shared.session_id), b""),
    }
}

fn dispatch_rpc(shared: &SharedState, msg: &Value, want_full: bool) -> Option<Value> {
    if let Some(arr) = msg.as_array() {
        let mut replies = Vec::new();
        for item in arr {
            if let Some(r) = dispatch_single(shared, item, want_full) {
                replies.push(r);
            }
        }
        return if replies.is_empty() { None } else { Some(Value::Array(replies)) };
    }
    dispatch_single(shared, msg, want_full)
}

fn ensure_catalog_loaded(shared: &SharedState) {
    let empty = shared.commands.lock().unwrap_or_else(PoisonError::into_inner).descriptors.is_empty();
    if !empty {
        return;
    }
    let loaded = {
        let mut srv = shared.server.lock().unwrap_or_else(PoisonError::into_inner);
        load_command_catalog(&mut srv)
    };
    if !loaded.descriptors.is_empty() {
        let extra = shared.extra_descriptors.as_ref().map_or(0, |f| f().len());
        let cmd_count = loaded.descriptors.len();
        *shared.commands.lock().unwrap_or_else(PoisonError::into_inner) = loaded;
        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.engine_commands_count = cmd_count;
        st.tools_count = tools::available(true).count() + extra + cmd_count;
    }
}

fn trim_tool_desc(tool: &mut Value) {
    if let Some(desc) = tool.get_mut("description")
        && let Some(s) = desc.as_str()
        && s.len() > 260
    {
        let cut = s.floor_char_boundary(257);
        *desc = Value::String(format!("{}...", &s[..cut]));
    }
}

fn dispatch_single(shared: &SharedState, msg: &Value, want_full: bool) -> Option<Value> {
    let rpc_method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned();

    if rpc_method == "tools/call"
        && let Some(params) = msg.get("params")
        && let Some(name) = params.get("name").and_then(Value::as_str)
    {
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));

        // 1. Host extra mobile tools (Rhai presets, Velato Lottie validation).
        if let Some(handler) = &shared.extra_handler
            && let Some(res) = handler(name, &args)
        {
            let id = id?;
            let result = match res {
                Ok(v) => json!({"content": [{"type": "text", "text": v.to_string()}], "isError": false}),
                Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
            };
            return Some(json!({"jsonrpc": "2.0", "id": id, "result": result}));
        }

        // 2. Dynamically exposed first-class engine command tools (`cmd_*` -> `command_run`).
        let mapped_cmd = shared
            .commands
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tool_to_cmd_id
            .get(name)
            .cloned();
        if let Some(cmd_id) = mapped_cmd {
            let rewritten = json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "method": "tools/call",
                "params": {
                    "name": "command_run",
                    "arguments": {
                        "id": cmd_id,
                        "params": args
                    }
                }
            });
            return shared.server.lock().unwrap_or_else(PoisonError::into_inner).handle(&rewritten);
        }
    }

    if rpc_method == "tools/list" {
        ensure_catalog_loaded(shared);
    }

    let mut reply = shared.server.lock().unwrap_or_else(PoisonError::into_inner).handle(msg)?;

    // Default compact mode (~20 KB, ~5K tokens) keeps Gemini/Claude/ChatGPT blazing fast:
    // curated tools already expose list_commands/describe_command/execute_command/command_run/
    // command_batch/run_script for 100% unrestricted access to ALL 771+ engine commands.
    // Pass `?full=1` on `/mcp/<token>?full=1` to expand all 771 flattened `cmd_*` tools.
    if rpc_method == "tools/list"
        && let Some(list) = reply.pointer_mut("/result/tools").and_then(Value::as_array_mut)
    {
        if let Some(extra_fn) = &shared.extra_descriptors {
            list.extend(extra_fn());
        }
        if want_full {
            let cmds = shared.commands.lock().unwrap_or_else(PoisonError::into_inner);
            list.extend(cmds.descriptors.iter().cloned());
        } else {
            for t in list.iter_mut() {
                trim_tool_desc(t);
            }
        }
    }

    Some(reply)
}

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn locate_helper(
    native_lib_dir: Option<&Path>,
    data_dir: Option<&Path>,
    lib_name: &str,
    bin_name: &str,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = native_lib_dir {
        candidates.push(dir.join(lib_name));
        candidates.push(dir.join(bin_name));
    }
    if let Some(dir) = data_dir {
        candidates.push(dir.join("bin").join(bin_name));
    }
    candidates.push(PathBuf::from(format!("/data/user/0/com.agy/files/.effectcraft-mcp/bin/{bin_name}")));
    candidates.push(PathBuf::from(format!("/data/user/0/com.agy/files/usr/bin/{bin_name}")));
    if let Ok(path_env) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_env) {
            candidates.push(p.join(bin_name));
        }
    }
    candidates.into_iter().find(|p| is_executable_file(p))
}

fn locate_cloudflared(native_lib_dir: Option<&Path>, data_dir: Option<&Path>) -> Option<PathBuf> {
    locate_helper(native_lib_dir, data_dir, "libcloudflared.so", "cloudflared")
}

fn locate_ectunnel(native_lib_dir: Option<&Path>, data_dir: Option<&Path>) -> Option<PathBuf> {
    locate_helper(native_lib_dir, data_dir, "libectunnel.so", "ectunnel")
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

/// Strictly matches ONLY a real assigned Cloudflare Quick Tunnel URL (`https://<subdomain>.trycloudflare.com`),
/// explicitly rejecting `api.trycloudflare.com/tunnel`, `www.trycloudflare.com`, `docs.trycloudflare.com`, etc.
pub fn extract_trycloudflare_url(line: &str) -> Option<String> {
    extract_provider_url(line, TunnelProvider::CloudflareQuick)
}

/// Strictly extracts a real assigned public HTTPS base URL for the given tunnel provider,
/// rejecting marketing/dashboard/API URLs (`dashboard.pinggy.io`, `console.serveo.net`, `api.trycloudflare.com`, etc.).
pub fn extract_provider_url(line: &str, provider: TunnelProvider) -> Option<String> {
    let mut search = line;
    let mut pinggy_fallback: Option<String> = None;
    while let Some(idx) = search.find("https://") {
        let rest = &search[idx + 8..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.')
            .unwrap_or(rest.len());
        let host = &rest[..end];
        let host_lower = host.to_ascii_lowercase();
        let matched = match provider {
            TunnelProvider::CloudflareQuick => {
                if let Some(sub) = host_lower.strip_suffix(".trycloudflare.com") {
                    let reserved = matches!(
                        sub,
                        "" | "api" | "www" | "developers" | "docs" | "dash" | "support"
                    );
                    !reserved && !sub.contains('.') && sub.len() >= 4
                } else {
                    false
                }
            }
            TunnelProvider::Pinggy => {
                let suffixes = [
                    ".free.pinggy.net",
                    ".run.pinggy-free.link",
                    ".free.pinggy.link",
                    ".a.free.pinggy.link",
                    ".pinggy.link",
                    ".a.pinggy.link",
                ];
                let ok = suffixes.iter().any(|sfx| {
                    host_lower
                        .strip_suffix(sfx)
                        .is_some_and(|sub| !sub.is_empty() && !matches!(sub, "dashboard" | "www" | "docs" | "api"))
                });
                if ok {
                    if host_lower.ends_with(".free.pinggy.net") {
                        return Some(format!("https://{host}"));
                    }
                    if pinggy_fallback.is_none() {
                        pinggy_fallback = Some(format!("https://{host}"));
                    }
                }
                false
            }
            TunnelProvider::LocalhostRun => {
                [".lhr.life", ".lhr.rocks"].iter().any(|sfx| {
                    host_lower
                        .strip_suffix(sfx)
                        .is_some_and(|sub| !sub.is_empty() && !sub.contains('.') && !matches!(sub, "admin" | "www" | "docs"))
                })
            }
            TunnelProvider::Serveo => {
                [".serveousercontent.com", ".serveo.net"].iter().any(|sfx| {
                    host_lower
                        .strip_suffix(sfx)
                        .is_some_and(|sub| !sub.is_empty() && !matches!(sub, "console" | "www" | "docs" | "api"))
                })
            }
            TunnelProvider::CloudRelay | TunnelProvider::Auto | TunnelProvider::CloudflareNamed => false,
        };
        if matched {
            return Some(format!("https://{host}"));
        }
        search = &rest[end..];
    }
    pinggy_fallback
}

fn pick_android_ssl_cert_dir() -> Option<&'static str> {
    for dir in ["/system/etc/security/cacerts", "/apex/com.android.conscrypt/cacerts"] {
        if Path::new(dir).is_dir() {
            return Some(dir);
        }
    }
    None
}

/// Parses a single RFC 1035 DNS question packet into `(domain, qtype, qclass, question_end_offset)`.
fn parse_dns_question(pkt: &[u8]) -> Option<(String, u16, u16, usize)> {
    if pkt.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    if qdcount == 0 {
        return None;
    }
    let mut off = 12usize;
    let mut domain = String::new();
    loop {
        let len = usize::from(*pkt.get(off)?);
        off += 1;
        if len == 0 {
            break;
        }
        if (len & 0xC0) != 0 {
            return None;
        }
        let end = off.checked_add(len)?;
        let label = std::str::from_utf8(pkt.get(off..end)?).ok()?;
        if !domain.is_empty() {
            domain.push('.');
        }
        domain.push_str(label);
        off = end;
        if domain.len() > 253 {
            return None;
        }
    }
    let qtype = u16::from_be_bytes([*pkt.get(off)?, *pkt.get(off + 1)?]);
    let qclass = u16::from_be_bytes([*pkt.get(off + 2)?, *pkt.get(off + 3)?]);
    let q_end = off.checked_add(4)?;
    if domain.is_empty() {
        return None;
    }
    Some((domain, qtype, qclass, q_end))
}

fn build_dns_response(query: &[u8], q_end: usize, qtype: u16, ips: &[IpAddr]) -> Vec<u8> {
    let count = ips.len().min(16);
    let mut out = Vec::with_capacity(q_end + count * 28);
    out.extend_from_slice(&query[0..2]);
    // QR=1, RD=1, RA=1, RCODE=0 (NOERROR)
    out.extend_from_slice(&[0x81, 0x80]);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(count as u16).to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&query[12..q_end]);
    for ip in ips.iter().take(count) {
        // Name compression pointer to offset 12 (the question QNAME).
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&qtype.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // IN
        out.extend_from_slice(&60u32.to_be_bytes()); // TTL 60s
        match ip {
            IpAddr::V4(v4) => {
                out.extend_from_slice(&4u16.to_be_bytes());
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.extend_from_slice(&16u16.to_be_bytes());
                out.extend_from_slice(&v6.octets());
            }
        }
    }
    out
}

fn forward_dns_udp(query: &[u8]) -> Option<Vec<u8>> {
    for upstream in ["1.1.1.1:53", "8.8.8.8:53"] {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else { continue };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(1800)));
        let _ = sock.set_write_timeout(Some(Duration::from_millis(1800)));
        if sock.send_to(query, upstream).is_err() {
            continue;
        }
        let mut resp = [0u8; 1500];
        if let Ok((n, _)) = sock.recv_from(&mut resp)
            && n >= 12
            && resp[0..2] == query[0..2]
        {
            return Some(resp[..n].to_vec());
        }
    }
    None
}

/// Starts a loopback UDP DNS relay backed by Android's native Bionic `getaddrinfo()` (`netd`).
/// Solves missing `/etc/resolv.conf` inside unrooted Android app sandboxes without root or VPNs.
fn start_dns_relay(shared: Arc<SharedState>) -> Option<u16> {
    let sock = UdpSocket::bind("127.0.0.1:0").ok()?;
    let port = sock.local_addr().ok()?.port();
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    thread::Builder::new()
        .name("ec-mcp-dns".into())
        .spawn(move || {
            let mut buf = [0u8; 1500];
            while shared.running.load(Ordering::Acquire) {
                let Ok((n, peer)) = sock.recv_from(&mut buf) else {
                    continue;
                };
                let pkt = &buf[..n];
                let Some((domain, qtype, _qclass, q_end)) = parse_dns_question(pkt) else {
                    continue;
                };
                let resp = if qtype == 1 || qtype == 28 {
                    match (domain.as_str(), 0u16).to_socket_addrs() {
                        Ok(addrs) => {
                            let mut ips = Vec::new();
                            for sa in addrs {
                                let ip = sa.ip();
                                let want = matches!(
                                    (qtype, ip),
                                    (1, IpAddr::V4(_)) | (28, IpAddr::V6(_))
                                );
                                if want && !ips.contains(&ip) {
                                    ips.push(ip);
                                }
                            }
                            build_dns_response(pkt, q_end, qtype, &ips)
                        }
                        Err(_) => forward_dns_udp(pkt)
                            .unwrap_or_else(|| build_dns_response(pkt, q_end, qtype, &[])),
                    }
                } else {
                    // For SRV / other queries, relay to public DNS or return empty NOERROR
                    // so cloudflared falls back cleanly to its built-in DoT (1.1.1.1:853) lookup.
                    forward_dns_udp(pkt)
                        .unwrap_or_else(|| build_dns_response(pkt, q_end, qtype, &[]))
                };
                let _ = sock.send_to(&resp, peer);
            }
        })
        .ok()?;
    Some(port)
}

fn kill_tunnel_child(shared: &SharedState) {
    if let Some(mut child) = shared.tunnel_child.lock().unwrap_or_else(PoisonError::into_inner).take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn pipe_reader_thread(stream: Option<impl Read + Send + 'static>, tx: mpsc::Sender<String>) {
    let Some(s) = stream else { return };
    let _ = thread::Builder::new().name("ec-tunnel-io".into()).spawn(move || {
        let reader = BufReader::new(s);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
}

fn configure_android_env(cmd: &mut Command, dns_port: Option<u16>) {
    cmd.env_remove("LD_LIBRARY_PATH");
    if let Some(dp) = dns_port {
        cmd.env("EC_DNS_SERVERS", format!("127.0.0.1:{dp}"));
        cmd.env("EC_FORCE_DNS", "1");
    }
    if let Some(cert_dir) = pick_android_ssl_cert_dir() {
        cmd.env("SSL_CERT_DIR", cert_dir);
    }
}

fn normalize_https_base(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    Some(with_scheme.trim_end_matches("/mcp").to_owned())
}

enum AttemptOutcome {
    Stopped,
    Failed(String),
}

struct AttemptEnv<'a> {
    dns_port: Option<u16>,
    native_lib_dir: Option<&'a Path>,
    data_dir: Option<&'a Path>,
    allow_fallback: bool,
}

fn http_to_ws_base(raw: &str) -> String {
    let base = normalize_https_base(raw).unwrap_or_else(|| DEFAULT_CLOUD_RELAY_URL.to_owned());
    if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        format!("wss://{base}")
    }
}

fn run_single_provider(
    shared: &Arc<SharedState>,
    provider: TunnelProvider,
    port: u16,
    cfg: &TunnelConfig,
    env: AttemptEnv<'_>,
) -> AttemptOutcome {
    let AttemptEnv { dns_port, native_lib_dir, data_dir, allow_fallback } = env;
    {
        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.state_label = format!("Connecting via {}…", provider.short_label());
        st.active_provider = None;
        st.public_base_url = None;
        st.public_url = None;
        st.last_error = None;
    }

    let mut relay_public_base: Option<String> = None;
    let mut cmd = match provider {
        TunnelProvider::CloudRelay => {
            let Some(bin) = locate_ectunnel(native_lib_dir, data_dir) else {
                return AttemptOutcome::Failed("ectunnel helper binary not found".to_owned());
            };
            let (tok, require_auth) = {
                let st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                (st.token.clone(), st.require_auth)
            };
            let base_raw = if cfg.relay_url.trim().is_empty() {
                DEFAULT_CLOUD_RELAY_URL
            } else {
                cfg.relay_url.trim()
            };
            let pub_base = normalize_https_base(base_raw)
                .unwrap_or_else(|| DEFAULT_CLOUD_RELAY_URL.to_owned());
            let ws_url = format!("{}/relay/{tok}", http_to_ws_base(base_raw));
            relay_public_base = Some(pub_base);

            let mut c = Command::new(&bin);
            configure_android_env(&mut c, dns_port);
            c.args(["--provider", "cloud-relay", "--relay-url"])
                .arg(ws_url)
                .args(["--local"])
                .arg(format!("127.0.0.1:{port}"));
            if require_auth && !tok.is_empty() {
                c.args(["--local-token", &tok]);
            }
            c
        }
        TunnelProvider::Pinggy | TunnelProvider::LocalhostRun | TunnelProvider::Serveo => {
            let Some(bin) = locate_ectunnel(native_lib_dir, data_dir) else {
                return AttemptOutcome::Failed("ectunnel helper binary not found".to_owned());
            };
            let mut c = Command::new(&bin);
            configure_android_env(&mut c, dns_port);
            c.args(["--provider", provider.as_str(), "--local"])
                .arg(format!("127.0.0.1:{port}"));
            if provider == TunnelProvider::Pinggy && !cfg.tunnel_token.trim().is_empty() {
                c.args(["--token", cfg.tunnel_token.trim()]);
            }
            if provider == TunnelProvider::Serveo && !cfg.subdomain.trim().is_empty() {
                c.args(["--subdomain", cfg.subdomain.trim()]);
            }
            c
        }
        TunnelProvider::CloudflareQuick => {
            let bin = match locate_cloudflared(native_lib_dir, data_dir) {
                Some(p) => p,
                None => match data_dir {
                    Some(dir) => {
                        {
                            let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                            st.state_label = "Downloading cloudflared…".to_owned();
                        }
                        match try_download_cloudflared(dir) {
                            Ok(p) => p,
                            Err(e) => return AttemptOutcome::Failed(e),
                        }
                    }
                    None => return AttemptOutcome::Failed("cloudflared binary not found".to_owned()),
                },
            };
            let mut c = Command::new(&bin);
            configure_android_env(&mut c, dns_port);
            c.args([
                "tunnel",
                "--no-autoupdate",
                "--protocol",
                "http2",
                "--edge-ip-version",
                "4",
                "--url",
            ])
            .arg(format!("http://127.0.0.1:{port}"));
            c
        }
        TunnelProvider::CloudflareNamed => {
            let token = cfg.tunnel_token.trim();
            if token.is_empty() {
                return AttemptOutcome::Failed("Cloudflare Named Tunnel requires a tunnel token".to_owned());
            }
            let Some(bin) = locate_cloudflared(native_lib_dir, data_dir) else {
                return AttemptOutcome::Failed("cloudflared binary not found".to_owned());
            };
            let mut c = Command::new(&bin);
            configure_android_env(&mut c, dns_port);
            c.args(["tunnel", "--no-autoupdate", "run", "--token", token]);
            c
        }
        TunnelProvider::Auto => return AttemptOutcome::Failed("internal: Auto expanded".to_owned()),
    };

    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(err) => {
            return AttemptOutcome::Failed(format!("failed to start {}: {err}", provider.short_label()));
        }
    };

    let (tx, rx) = mpsc::channel::<String>();
    pipe_reader_thread(child.stdout.take(), tx.clone());
    pipe_reader_thread(child.stderr.take(), tx);
    *shared.tunnel_child.lock().unwrap_or_else(PoisonError::into_inner) = Some(child);

    if provider == TunnelProvider::CloudflareNamed
        && let Some(base) = normalize_https_base(&cfg.public_url_override)
    {
        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.public_base_url = Some(base.clone());
        st.public_url = Some(format!("{base}/mcp"));
        st.active_provider = Some(provider.short_label().to_owned());
        st.state_label = format!("Connecting via {}…", provider.short_label());
    }

    let deadline = if allow_fallback {
        let secs = match provider {
            TunnelProvider::CloudflareQuick => 25,
            _ => 15,
        };
        Some(Instant::now() + Duration::from_secs(secs))
    } else {
        None
    };

    let mut got_url = false;
    let mut last_line = String::new();
    let mut err_hint = String::new();

    loop {
        if !shared.running.load(Ordering::Acquire) {
            kill_tunnel_child(shared);
            return AttemptOutcome::Stopped;
        }
        let timeout = if !got_url && let Some(dl) = deadline {
            match dl.checked_duration_since(Instant::now()) {
                Some(rem) => rem.min(Duration::from_millis(300)),
                None => {
                    kill_tunnel_child(shared);
                    return AttemptOutcome::Failed(format!("{} timed out waiting for HTTPS URL", provider.short_label()));
                }
            }
        } else {
            Duration::from_millis(300)
        };

        match rx.recv_timeout(timeout) {
            Ok(line) => {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    last_line = trimmed.to_owned();
                    if trimmed.contains(" ERR ")
                        || trimmed.contains("failed to ")
                        || trimmed.contains("ectunnel failed")
                        || trimmed.contains("ectunnel error")
                    {
                        err_hint = trimmed.to_owned();
                    }
                }
                if provider != TunnelProvider::CloudflareNamed
                    && let Some(base_url) = extract_provider_url(&line, provider)
                {
                    got_url = true;
                    let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.public_base_url = Some(base_url.clone());
                    st.public_url = Some(format!("{base_url}/mcp"));
                    st.active_provider = Some(provider.short_label().to_owned());
                    if matches!(
                        provider,
                        TunnelProvider::Pinggy | TunnelProvider::LocalhostRun | TunnelProvider::Serveo
                    ) {
                        st.state_label = format!("Online HTTPS Ready ({})", provider.short_label());
                    } else if !st.state_label.starts_with("Online HTTPS Ready") {
                        st.state_label = format!("{} Connecting…", provider.short_label());
                    }
                    st.last_error = None;
                }
                if line.contains("ECTUNNEL_RELAY_CONNECTED")
                    && let Some(base) = &relay_public_base
                {
                    got_url = true;
                    let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.public_base_url = Some(base.clone());
                    st.public_url = Some(format!("{base}/mcp"));
                    st.active_provider = Some(provider.short_label().to_owned());
                    st.state_label = "Online HTTPS Ready (Cloud Relay)".to_owned();
                    st.last_error = None;
                }
                if line.contains("ECTUNNEL_RELAY_RETRY") {
                    let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                    if !got_url {
                        st.state_label = "Cloud Relay Reconnecting…".to_owned();
                        st.last_error = Some(trimmed.to_owned());
                    }
                }
                if line.contains("Registered tunnel connection") {
                    got_url = true;
                    let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.active_provider = Some(provider.short_label().to_owned());
                    st.state_label = format!("Online HTTPS Ready ({})", provider.short_label());
                    st.last_error = None;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    kill_tunnel_child(shared);
    if !shared.running.load(Ordering::Acquire) {
        return AttemptOutcome::Stopped;
    }
    let reason = if !err_hint.is_empty() {
        err_hint
    } else if !last_line.is_empty() {
        last_line
    } else {
        format!("{} exited unexpectedly", provider.short_label())
    };
    AttemptOutcome::Failed(reason)
}

fn run_tunnel_worker(
    shared: Arc<SharedState>,
    port: u16,
    cfg: TunnelConfig,
    native_lib_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
) {
    let dns_port = start_dns_relay(Arc::clone(&shared));
    let requested = cfg.provider.unwrap_or(TunnelProvider::CloudRelay);
    let plan: Vec<TunnelProvider> = match requested {
        TunnelProvider::Auto => vec![
            TunnelProvider::CloudRelay,
            TunnelProvider::Pinggy,
            TunnelProvider::LocalhostRun,
            TunnelProvider::Serveo,
            TunnelProvider::CloudflareQuick,
        ],
        other => vec![other],
    };
    let allow_fallback = plan.len() > 1;
    let mut errors = Vec::new();

    for (idx, provider) in plan.iter().copied().enumerate() {
        if !shared.running.load(Ordering::Acquire) {
            return;
        }
        let has_more = idx + 1 < plan.len();
        match run_single_provider(
            &shared,
            provider,
            port,
            &cfg,
            AttemptEnv {
                dns_port,
                native_lib_dir: native_lib_dir.as_deref(),
                data_dir: data_dir.as_deref(),
                allow_fallback: allow_fallback && has_more,
            },
        ) {
            AttemptOutcome::Stopped => return,
            AttemptOutcome::Failed(reason) => {
                errors.push(format!("{}: {reason}", provider.short_label()));
            }
        }
    }

    if shared.running.load(Ordering::Acquire) {
        let mut st = shared.status.lock().unwrap_or_else(PoisonError::into_inner);
        st.active_provider = None;
        st.public_base_url = None;
        st.public_url = None;
        st.state_label = "Local Ready (Tunnel Exited)".to_owned();
        st.last_error = Some(errors.join(" | "));
    }
}
