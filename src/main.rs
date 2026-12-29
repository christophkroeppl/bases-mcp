//! The server entrypoint: two transports, one vault, one tool surface.
//!
//! # stdout is sacred on the stdio path
//!
//! On stdio, stdout IS the protocol stream, so a single stray `println!`
//! anywhere in the dependency chain injects a line of prose into JSON-RPC and
//! the client drops the connection. The rule is absolute: diagnostics go to
//! stderr, and nothing goes to stdout except what the transport itself writes.
//! The HTTP path is not subject to that rule — its transport owns the socket —
//! but it honours it anyway, so one code path cannot teach a habit the other
//! one forbids.
//!
//! # Both transports are the same server
//!
//! [`serve_stdio`] and [`serve_http`] differ only in how they hand bytes to
//! rmcp. Both index the same vault through [`Resolver::open`] and both serve the
//! same [`ToolSurface`], so `tools/list` and `tools/call` cannot drift between
//! them — there is one definition of the surface, in `tools::tool_definitions`.
//! `tests/http_transport.rs` asserts both over the wire: the HTTP transport
//! ends to end, and the stdio transport's handshake.

use std::net::SocketAddr;
use std::process::ExitCode;

use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::StreamableHttpService;

use bases_mcp::audit::{AuditConfigResult, parse_audit_config};
use bases_mcp::config::{ConfigResult, NAME, open_source, parse_config, process_env};
use bases_mcp::service::Resolver;
use bases_mcp::tools::ToolSurface;
use bases_mcp::transport::{
    HTTP_PATH, HttpEndpoint, MAX_SESSIONS, Transport, router, select_transport, session_manager,
    usage, wants_help,
};

/// Start the server on the named transport, or exit non-zero explaining why not.
#[tokio::main]
async fn main() -> ExitCode {
    // Help is answered before the transport is chosen, and on stdout: no
    // transport has taken stdout yet, so this cannot corrupt a protocol stream.
    // `args_os`, because `args` panics on an argument that is not UTF-8.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if wants_help(args.iter().cloned()) {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }

    let transport = match select_transport(args.into_iter()) {
        Ok(transport) => transport,
        Err(message) => {
            warn(&message);
            return ExitCode::FAILURE;
        }
    };

    let outcome = match transport {
        Transport::Stdio => serve_stdio().await,
        Transport::Http => serve_http().await,
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            warn(&message);
            ExitCode::FAILURE
        }
    }
}

/// Serve one client over stdin/stdout, until it disconnects.
async fn serve_stdio() -> Result<(), String> {
    let resolver = open_resolver().await?;
    let audit = open_audit("stdio")?;

    // Past this line, silence. The transport owns stdout from here on.
    let server = ToolSurface::new(std::sync::Arc::new(resolver)).with_audit(audit, "stdio");
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|error| error.to_string())?;
    let reason = service.waiting().await.map_err(|error| error.to_string())?;
    warn(&format!("disconnected: {reason:?}"));
    Ok(())
}

/// Serve any number of clients over Streamable HTTP, until the process is
/// killed.
///
/// Each `initialize` creates a session; the id comes back on the
/// `Mcp-Session-Id` header and the client echoes it on every later request.
async fn serve_http() -> Result<(), String> {
    let resolver = open_resolver().await?;
    let audit = open_audit("http")?;

    // The endpoint is parsed here rather than read at bind time: a bad
    // MCP_HTTP_HOST or MCP_HTTP_PORT is refused before anything is opened, and
    // `allowed_hosts` is derived from the same value the listener binds so the
    // two cannot disagree — see `HttpEndpoint`.
    let endpoint = HttpEndpoint::from_env()?;
    // Owned, so the borrow of `endpoint` ends here and the spawned servers below
    // can be `'static`.
    let addresses: Vec<SocketAddr> = endpoint.addresses().to_vec();

    // One vault, one Resolver, shared by every session. `Arc` rather than a
    // per-session clone because the index is the same bytes for every client,
    // and the `RwLock` inside it is what makes sharing it sound. rmcp calls the
    // factory per session, so each session gets its own `ToolSurface` wrapping
    // the shared state.
    let factory = std::sync::Arc::new(resolver);

    // The audit sink is shared by every session too: it is one trail, and a
    // per-session file would be six trails interleaved in one directory.
    let sink = std::sync::Arc::clone(&audit);

    // The service is a tower `Service`, and axum drives it directly. It handles
    // every method itself — POST for a request, GET for the SSE stream, DELETE
    // to close a session — so the whole router is that one service at `HTTP_PATH`.
    // Built once and cloned per listener: `Router` is cheap to clone and the
    // sessions are independent, so one router can serve several sockets.
    let config = endpoint.rmcp_config();
    let cancellation = config.cancellation_token.clone();
    let manager = std::sync::Arc::new(session_manager());
    let app = {
        let service = StreamableHttpService::new(
            move || {
                Ok(ToolSurface::new(std::sync::Arc::clone(&factory))
                    .with_audit(std::sync::Arc::clone(&sink), "http"))
            },
            std::sync::Arc::clone(&manager),
            config,
        );
        router(service, manager, MAX_SESSIONS)
    };

    // A shutdown is SIGTERM or SIGINT, and it is awaited. systemd sends SIGTERM
    // and waits; a server that ignored it would be SIGKILLed after the timeout,
    // dropping in-flight requests.
    //
    // The handlers are installed before the address is announced. Installed by the
    // server tasks, a SIGTERM in the gap between the two met the default action
    // and killed the process.
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).map_err(|error| error.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|error| error.to_string())?;
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let (force, mut force_seen) = tokio::sync::watch::channel(false);
    let coordinator = tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = interrupt.recv() => {}
        }
        // Nobody listening means every server has already returned. Stopping
        // ends acceptance and lets in-flight requests finish; a standing SSE
        // stream never finishes, so after a grace the transport is cancelled
        // to end its streams and sessions, and after another grace the
        // servers are returned from anyway.
        let _ = stop.send(true);
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        cancellation.cancel();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let _ = force.send(true);
    });

    // A name may resolve to several addresses and every one is bound: a client
    // that resolved a different address of the same name must not be refused.
    //
    // `MCP_HTTP_PORT=0` asks the kernel for a port, and it is asked ONCE: every
    // later address reuses the first answer, or a client that resolved the name
    // differently would need a different port too.
    let mut listeners: Vec<(SocketAddr, tokio::net::TcpListener)> = Vec::new();
    for mut address in addresses {
        if address.port() == 0
            && let Some((first, _)) = listeners.first()
        {
            address.set_port(first.port());
        }
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .map_err(|error| format!("cannot bind {address}: {error}"))?;
        // Only the bound address can be dialled when the kernel chose the port.
        let bound = listener.local_addr().unwrap_or(address);
        listeners.push((bound, listener));
    }

    // `0.0.0.0` means rmcp was told to accept any `Host`, which is the
    // operator's choice and is not a default they can undo. Saying so on stderr
    // is the only place a listener that serves every interface announces it.
    if endpoint.allowed_hosts().is_empty() {
        eprintln!(
            "{}: every interface is bound, so every Host header is accepted. \
             This listener is network-accessible and has no authentication; it is \
             safe only on a network you trust. See docs/divergences.md.",
            NAME
        );
    }
    for (address, _) in &listeners {
        eprintln!("{NAME}: listening on http://{address}{HTTP_PATH} (streamable HTTP)");
    }
    let mut servers = tokio::task::JoinSet::new();
    for (address, listener) in listeners {
        let app = app.clone();
        let mut stopped = stopped.clone();
        servers.spawn(async move {
            // `into_make_service_with_connect_info` is what puts the peer's
            // address into the request, so the audit trail can name where a
            // call came from. Without it the trail says who called what and
            // not from where, which is the half of the question a caller
            // cannot forge.
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                // An error means the signal task is gone, which only happens as
                // the process exits.
                let _ = stopped.wait_for(|stop| *stop).await;
            })
            .await
            .map_err(|error| format!("{address}: {error}"))
        });
    }
    let mut force_disabled = false;
    let outcome = loop {
        if servers.is_empty() {
            break Ok(());
        }
        tokio::select! {
            joined = servers.join_next() => match joined {
                Some(Ok(Ok(()))) => {}
                Some(Ok(Err(message))) => break Err(message),
                Some(Err(error)) => break Err(error.to_string()),
                None => break Ok(()),
            },
            forced = force_seen.wait_for(|forced| *forced), if !force_disabled => {
                match forced {
                    Ok(_) => {
                        eprintln!(
                            "{NAME}: the shutdown grace expired, so the servers \
                             are stopped anyway"
                        );
                        break Ok(());
                    }
                    Err(_) => force_disabled = true,
                }
            }
        }
    };
    coordinator.abort();
    outcome
}

/// Open the audit trail.
///
/// The configuration is read from the environment here, and a refusal is
/// fatal: a server whose audit trail silently goes nowhere is the thing the
/// trail exists to prevent, and a half-started server is worse than one that
/// never ran.
fn open_audit(transport: &str) -> Result<std::sync::Arc<dyn bases_mcp::audit::AuditSink>, String> {
    let config = match parse_audit_config(&process_env()) {
        AuditConfigResult::Ok { config, warnings } => {
            for warning in warnings {
                warn(&warning);
            }
            config
        }
        AuditConfigResult::Err { message } => return Err(message),
    };
    let sink = config.open()?;
    // Where the trail goes is said ONCE, on stderr, at startup. An operator
    // who cannot tell whether the trail is running has no way to know it is
    // recording.
    warn(&format!(
        "audit trail on the {transport} transport: {}",
        config.describe()
    ));
    Ok(std::sync::Arc::from(sink))
}

/// Parse the environment and index the vault it names.
///
/// Shared by both transports, so a bad `BASES_MCP_VAULT` is refused with the
/// same message however the client arrived. Every failure is fatal: a
/// half-started server is worse than one that never ran.
async fn open_resolver() -> Result<Resolver, String> {
    let config = match parse_config(&process_env()) {
        ConfigResult::Ok { config, warnings } => {
            for warning in warnings {
                warn(&warning);
            }
            config
        }
        ConfigResult::Err { message } => return Err(message),
    };

    // The directory is checked before the resolver opens it, because
    // `FsVaultSource` swallows a failed `readdir`: a mistyped `BASES_MCP_VAULT`
    // would otherwise index as a vault with no notes, and every Base would come
    // back with zero rows. See `config::open_source`.
    let source = open_source(&config).map_err(|error| error.message().to_string())?;
    Resolver::open(source)
        .await
        .map_err(|error| error.message().to_string())
}

/// A diagnostic on stderr. Never stdout, at no point, for any reason.
fn warn(message: &str) {
    eprintln!("{NAME}: {message}");
}
