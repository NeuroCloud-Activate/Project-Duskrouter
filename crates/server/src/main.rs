#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use duskrouter_server::{AppState, build_router, healthcheck_url, listen_addr};
use axum::serve::ListenerExt;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tracing_subscriber::fmt::SubscriberBuilder;

/// Raise the Windows timer resolution to 1 ms for the process
/// lifetime. Tokio's `Sleep` on Windows is quantized by the OS
/// timer resolution: at the default 15.6 ms resolution every
/// sub-15 ms sleep — handler yields, keepalives, settle polls —
/// fires a full tick late, which measured as the sequential
/// tool-loop p99 plateau (~16 ms) while every handler span
/// stayed sub-ms. Isolated repro (2026-12-24): a bare tokio
/// program's 0.1 ms sleep measured p50 15.56 ms; with 1 ms
/// resolution, 1.50 ms. `timeBeginPeriod` is process-wide and
/// reference-counted by Windows; the matching `timeEndPeriod`
/// at exit is best-effort. No-op on non-Windows.
#[cfg(windows)]
fn raise_timer_resolution() {
    #[allow(non_camel_case_types)]
    type UINT = u32;
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeBeginPeriod(uPeriod: UINT) -> UINT;
    }
    unsafe {
        let _ = timeBeginPeriod(1);
    }
}

/// Pair the `timeBeginPeriod(1)` in `raise_timer_resolution` with
/// `timeEndPeriod(1)` at exit, releasing the raised 1 ms resolution
/// the doc comment promises. Called from `main` just before
/// `std::process::exit` (which skips destructors). Best-effort.
#[cfg(windows)]
fn restore_timer_resolution() {
    #[allow(non_camel_case_types)]
    type UINT = u32;
    #[link(name = "winmm")]
    unsafe extern "system" {
        fn timeEndPeriod(uPeriod: UINT) -> UINT;
    }
    unsafe {
        let _ = timeEndPeriod(1);
    }
}

#[cfg(not(windows))]
fn raise_timer_resolution() {}

#[cfg(not(windows))]
fn restore_timer_resolution() {}

fn main() {
    raise_timer_resolution();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(
            std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(4),
        )
        .enable_all()
        .build()
        .expect("failed to build tokio multi-thread runtime");

    let exit_code = runtime.block_on(async move {
        let args: Vec<String> = std::env::args().skip(1).collect();
        init_tracing();

        match args.first().map(String::as_str) {
            Some("healthcheck") => {
                // Default bind is loopback (tunnel-only): cloudflared
                // connects from 127.0.0.1, so only the tunnel reaches the
                // origin. DUSKROUTER_LISTEN=0.0.0.0:4141 opts into LAN mode.
                let listen = listen_value(&args[1..])
                    .or_else(|| std::env::var("DUSKROUTER_LISTEN").ok())
                    .unwrap_or_else(|| "127.0.0.1:4141".to_owned());
                run_healthcheck(&listen).await
            }
            Some("mcp-stdio") => {
                let data_dir = std::env::var("DUSKROUTER_DATA_DIR")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "/data".to_string());
                let state =
                    AppState::new().with_data_dir(std::path::PathBuf::from(data_dir));
                match duskrouter_server::mcp::run_stdio(state).await {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("duskrouter mcp-stdio error: {error}");
                        1
                    }
                }
            }
            Some("serve") => {
                let listen = listen_addr(listen_value(&args[1..]).as_deref());
                run_server(listen).await
            }
            Some("reset-login") => {
                let data_dir = std::env::var("DUSKROUTER_DATA_DIR")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "/data".to_string());
                run_reset_login(std::path::PathBuf::from(data_dir))
            }
            None => {
                // Bare launch: print usage instead of panicking on
                // `args[1..]` (HIGH-1). The container entrypoint
                // always passes `serve`.
                eprintln!("usage: duskrouter [serve [--listen <addr>]|healthcheck [--listen <addr>]|mcp-stdio|reset-login]");
                2
            }
            Some(other) => {
                eprintln!("unknown subcommand: {other}");
                eprintln!("usage: duskrouter [serve [--listen <addr>]|healthcheck [--listen <addr>]|mcp-stdio|reset-login]");
                2
            }
        }
    });

    restore_timer_resolution();
    std::process::exit(exit_code);
}

fn init_tracing() {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".to_owned());
    let subscriber = SubscriberBuilder::default()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .finish();
    let _ = tracing::subscriber::set_global_default(subscriber);
}

fn listen_value(arguments: &[String]) -> Option<String> {
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        if argument == "--listen" {
            return arguments.get(index + 1).cloned();
        }
        if let Some(value) = argument.strip_prefix("--listen=") {
            return Some(value.to_owned());
        }
        index += 1;
    }
    None
}

/// `duskrouter reset-login` (recovery for a lost admin password):
/// drops the stored admin username+password and writes a fresh
/// one-time setup token, re-arming first-run setup. Provider keys
/// and the master key are kept. Runs on the data dir directly, so
/// `docker exec <container> /duskrouter reset-login` works on the
/// distroless image (no shell needed). The token value itself is
/// never printed — only its path, like first boot.
fn run_reset_login(data_dir: std::path::PathBuf) -> i32 {
    let store = match duskrouter_server::store::Store::open(&data_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("duskrouter reset-login: store open failed: {e}");
            return 1;
        }
    };
    let svc = match duskrouter_server::auth::AuthService::open(data_dir.clone(), std::sync::Arc::new(store)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("duskrouter reset-login: auth open failed: {e}");
            return 1;
        }
    };
    match svc.reset_admin_login() {
        Ok(path) => {
            println!(
                "Admin login reset. Restart the server if it is running, then open the GUI sign-in page and complete first-time setup with the one-time setup token in: {}",
                path.display()
            );
            0
        }
        Err(e) => {
            eprintln!("duskrouter reset-login failed: {e}");
            1
        }
    }
}

async fn run_server(listen: SocketAddr) -> i32 {
    let listener = match TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("failed to bind {listen}: {error}");
            return 1;
        }
    };

    tracing::info!(%listen, "duskrouter listening");
    let data_dir = std::env::var("DUSKROUTER_DATA_DIR")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/data".to_string());
    // C1 fail-closed: an explicitly configured data dir that won't
    // open must refuse to serve (nonzero exit), never legacy no-auth.
    let state = match AppState::new().with_data_dir_required(std::path::PathBuf::from(&data_dir)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("duskrouter: refusing to serve unauthenticated: {e} (data dir {data_dir})");
            return 1;
        }
    };
    // Graceful shutdown (DEFECT 1 smoke): as container PID 1 the
    // process must honor SIGTERM — without a handler `docker stop`
    // escalates to SIGKILL (exit 137) and the store writer never
    // drains. `with_graceful_shutdown` + a WAL flush give a clean
    // exit; the 10 s stop grace in compose covers the drain.
    let store_for_flush = state.auth_service().map(|svc| svc.store().clone());
    // Records review C2 shutdown path: every pending episode
    // closes during graceful shutdown, before the store flush.
    let sessions_for_close = state.proxy_runtime().sessions.clone();
    let app = build_router(state);
    // PERF: TCP_NODELAY on accepted sockets (axum `tap_io` seam).
    // SSE responses are many small writes; with Nagle on, a warm
    // keep-alive socket holds each small segment for the peer's
    // delayed ACK (a Windows tick, ~15.6 ms, per turn — measured
    // as a 15 ms plateau on sequential tool-loop turns).
    let listener = listener.tap_io(|stream| {
        let _ = stream.set_nodelay(true);
    });
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await;
    if let Some(sessions) = sessions_for_close.as_ref() {
        let closed = sessions.close_all_pending(duskrouter_server::upstream::now_ms());
        if closed > 0 {
            eprintln!("closed {closed} pending episode(s) at shutdown");
        }
    }
    if let Some(store) = store_for_flush {
        // Flush WAL through the writer queue so buffered rows land in
        // the main DB file before exit (never blocks the runtime), then
        // shut the writer down: `flush()` alone checkpoints but leaves
        // queued fire-and-forget rows exposed if the process exits
        // before Drop fires (and `std::process::exit` in `main` skips
        // Drop entirely) — a hard kill there silently loses them.
        // `shutdown()` drains the writer queue and joins the thread;
        // its ack wait is bounded (Job::Shutdown has no wal retry
        // beyond 500 ms in-job), so shutdown never hangs unbounded.
        let _ = store.flush();
        let _ = store.shutdown();
    }
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("server error: {error}");
            1
        }
    }
}

/// Resolves on SIGTERM (container stop) or Ctrl-C (dev). Poll-driven;
/// no task is spawned, so nothing leaks past the serve future.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn run_healthcheck(listen: &str) -> i32 {
    let url = healthcheck_url(listen);
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            eprintln!("failed to build healthcheck client: {error}");
            return 1;
        }
    };

    match client.get(url).send().await {
        Ok(response) if response.status().is_success() => 0,
        Ok(response) => {
            eprintln!("healthcheck failed with status {}", response.status());
            1
        }
        Err(error) => {
            eprintln!("healthcheck failed: {error}");
            1
        }
    }
}
