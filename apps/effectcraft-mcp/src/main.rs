//! Standalone EffectCraft MCP server binary.
//!
//! Supports:
//! - `--local` (default): HTTP/1.1 MCP server on `http://127.0.0.1:<port>/mcp`
//! - `--online`: Local HTTP MCP + Cloudflare HTTPS Quick Tunnel (`https://*.trycloudflare.com/mcp`)
//! - `--stdio`: Classic newline-delimited JSON-RPC 2.0 MCP over stdin/stdout
//! - `--bridge <port|host:port>`: Bridge to a live EffectCraft app control channel
//! - `--port <N>` (default `9877`)
//! - `--token <tok>` / `--no-auth`

#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../../effectcraft-android/src/mcp_http.rs"]
mod mcp_http;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use effectcraft_automation::{Backend, BridgeClient, McpServer, SignIn};

fn print_help() {
    println!(
        "effectcraft-mcp {}\n\
         Standalone EffectCraft MCP server (Local HTTP, Online HTTPS, or stdio).\n\n\
         Usage:\n\
           effectcraft-mcp [--local | --online | --stdio] [--port 9877] [--bridge <port>] [--token <tok> | --no-auth]\n\n\
         Options:\n\
           --local                 Start local HTTP MCP server on http://127.0.0.1:<port>/mcp (default)\n\
           --online                Start local server + instant public HTTPS tunnel\n\
           --provider <name>       Online provider: cloud-relay (default), auto, pinggy, localhost-run, serveo, cf-quick, cf-named\n\
           --relay-url <url>       Cloudflare Workers relay base URL (default: https://mcp.effectcraft-mcp.workers.dev)\n\
           --tunnel-token <tok>    Optional token for Pinggy Pro or Cloudflare Named Tunnel\n\
           --public-url <url>      Public HTTPS domain for cf-named (e.g. https://mcp.example.com)\n\
           --subdomain <name>      Optional custom subdomain for Serveo\n\
           --stdio                 Serve MCP JSON-RPC 2.0 over stdin/stdout\n\
           --port <N>              Local HTTP port (default: 9877)\n\
           --bridge <addr>         Bridge to running EffectCraft app control channel (PORT or 127.0.0.1:PORT)\n\
           --token <tok>           Use a specific Bearer token instead of generating a random one\n\
           --no-auth               Disable Bearer token check (use only on trusted local loopback)\n\
           -h, --help              Show this help",
        env!("CARGO_PKG_VERSION")
    );
}

fn build_backend(bridge: Option<&str>) -> Result<Backend, String> {
    match bridge {
        Some(addr) => {
            let client = BridgeClient::new(addr, SignIn::None).map_err(|e| e.to_string())?;
            Ok(Backend::window(client))
        }
        None => Ok(Backend::headless(effectcraft_host::session())),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut mode = mcp_http::McpMode::Local;
    let mut provider = mcp_http::TunnelProvider::CloudRelay;
    let mut relay_url = mcp_http::DEFAULT_CLOUD_RELAY_URL.to_owned();
    let mut tunnel_token = String::new();
    let mut public_url_override = String::new();
    let mut subdomain = String::new();
    let mut stdio = false;
    let mut port = mcp_http::DEFAULT_MCP_PORT;
    let mut bridge: Option<String> = None;
    let mut token: Option<String> = None;
    let mut require_auth = true;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "--local" => mode = mcp_http::McpMode::Local,
            "--online" => mode = mcp_http::McpMode::OnlineHttps,
            "--provider" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --provider requires auto|pinggy|localhost-run|serveo|cf-quick|cf-named");
                    std::process::exit(2);
                };
                provider = match mcp_http::TunnelProvider::parse(val) {
                    Some(p) => p,
                    None => {
                        eprintln!("error: unknown provider `{val}`");
                        std::process::exit(2);
                    }
                };
                mode = mcp_http::McpMode::OnlineHttps;
            }
            "--relay-url" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --relay-url requires a URL");
                    std::process::exit(2);
                };
                relay_url = val.clone();
            }
            "--tunnel-token" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --tunnel-token requires a token string");
                    std::process::exit(2);
                };
                tunnel_token = val.clone();
            }
            "--public-url" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --public-url requires a URL");
                    std::process::exit(2);
                };
                public_url_override = val.clone();
            }
            "--subdomain" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --subdomain requires a name");
                    std::process::exit(2);
                };
                subdomain = val.clone();
            }
            "--stdio" => stdio = true,
            "--no-auth" => require_auth = false,
            "--port" => {
                i += 1;
                port = args.get(i).and_then(|s| s.parse::<u16>().ok()).unwrap_or_else(|| {
                    eprintln!("error: --port requires a valid port number");
                    std::process::exit(2);
                });
            }
            "--bridge" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --bridge requires PORT or 127.0.0.1:PORT");
                    std::process::exit(2);
                };
                bridge = Some(val.clone());
            }
            "--token" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("error: --token requires a token string");
                    std::process::exit(2);
                };
                token = Some(val.clone());
            }
            other => {
                eprintln!("unknown option: {other}\nRun with --help for usage.");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let backend = match build_backend(bridge.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("effectcraft-mcp: backend error: {e}");
            std::process::exit(1);
        }
    };
    let mut server = McpServer::new(backend);

    if stdio {
        if let Err(e) = server.serve_stdio() {
            eprintln!("effectcraft-mcp: stdio error: {e}");
            std::process::exit(1);
        }
        return;
    }

    let data_dir = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".effectcraft-mcp"));
    let final_token = token.or_else(|| {
        if mode == mcp_http::McpMode::OnlineHttps
            && matches!(provider, mcp_http::TunnelProvider::CloudRelay | mcp_http::TunnelProvider::Auto)
        {
            data_dir.as_deref().map(mcp_http::load_or_create_persistent_token)
        } else {
            None
        }
    });
    let handle = match mcp_http::start_server(
        server,
        mcp_http::ServerOptions {
            port,
            mode: mode.clone(),
            tunnel: mcp_http::TunnelConfig {
                provider: Some(provider),
                relay_url,
                tunnel_token,
                public_url_override,
                subdomain,
            },
            token: final_token,
            require_auth,
            native_lib_dir: None,
            data_dir,
            keepalive_flag: None,
            preload_catalog: true,
            extra_descriptors: None,
            extra_handler: None,
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("effectcraft-mcp: failed to start: {e}");
            std::process::exit(1);
        }
    };

    let init = handle.status();
    println!("EffectCraft MCP Server started ({})", init.mode.as_str());
    println!("Local URL : {}", init.local_url);
    if init.require_auth {
        println!("Token     : {}", init.token);
    } else {
        println!("Auth      : disabled (--no-auth)");
    }
    println!("Tools     : {} total ({} engine commands + curated)", init.tools_count, init.engine_commands_count);

    let mut printed_online = false;
    let keep = Arc::new(AtomicBool::new(true));
    while keep.load(Ordering::Relaxed) {
        let st = handle.status();
        if mode == mcp_http::McpMode::OnlineHttps && !printed_online {
            if st.public_base_url.is_some() {
                if let Some(ap) = &st.active_provider {
                    println!("Provider    : {ap}");
                }
                println!("1-Paste URL: {}", st.best_paste_url());
                if let Some(pub_url) = &st.public_url {
                    println!("Header URL : {pub_url}");
                }
                println!("\nMCP Client Config:\n{}", st.client_config_json());
                printed_online = true;
            } else if let Some(err) = &st.last_error {
                eprintln!("Online tunnel warning: {err}");
                printed_online = true;
            }
        }
        if !st.running {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    keep.store(false, Ordering::Relaxed);
}
