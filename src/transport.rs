//! Which transport to serve, and how to choose it.
//!
//! This lives in the library rather than in `main.rs` because the choice is
//! application behaviour with a refusal path, and a refusal path nobody tests
//! is a refusal nobody has seen. The binary only decides *when* to ask; the
//! rules of the answer are here, next to the vault configuration they sit
//! beside.
//!
//! `stdio` is the default: it is what a desktop agent launches, and it needs
//! no address. `http` needs one, so it also owns the address, the path, and
//! the one refusal the path implies — a bind address is served only to clients
//! whose `Host` names it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;

/// The path the HTTP transport serves on. rmcp's service handles every method
/// itself — POST for a request, GET for the SSE stream, DELETE to close a
/// session — so the router is that one service nested at this prefix. A prefix
/// rather than the bare root: a deployment usually has something else on `/`.
pub const HTTP_PATH: &str = "/mcp";

/// The largest POST body the HTTP transport accepts, in bytes.
///
/// Stated here rather than inherited so an upstream default change cannot
/// lift it: a `write_note` payload is far below this, and anything above it
/// is not a call this server needs to read in full to refuse.
pub const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;

/// How long a session may sit idle before the transport closes it.
pub const SESSION_IDLE: Duration = Duration::from_secs(5 * 60);

/// The most sessions the HTTP transport holds at once.
///
/// rmcp has no cap of its own, so a client that opened sessions without
/// closing them could grow the manager without bound; see [`router`].
pub const MAX_SESSIONS: usize = 256;

/// How long a client may take to send one request body.
///
/// Enough for the largest body over a slow link. Without it a request that never
/// finishes is held for as long as its socket stays open.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(60);

/// A variable read lossily, so a non-UTF-8 value reaches the refusals
/// naming it instead of looking unset — `std::env::var` errs on one, and
/// treating that as absent would silently serve the default.
fn env_lossy(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// The transport to serve on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    /// One client, over stdin/stdout. The default.
    #[default]
    Stdio,
    /// Any number of clients, over HTTP. Streamable HTTP with SSE responses.
    Http,
}

/// The address the HTTP transport binds, and every name rmcp will accept on it.
///
/// One value rather than an address plus a list, because rmcp's
/// `allowed_hosts` cannot be derived from the address at request time: rmcp
/// rejects a `Host` it does not recognise with a bare `403 Forbidden`, so the
/// two have to agree at startup or the server listens on the network and
/// serves nothing. See [`allowed_hosts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpEndpoint {
    addresses: Vec<SocketAddr>,
    allowed_hosts: Vec<String>,
}

impl HttpEndpoint {
    /// Read the address the operator asked for, refusing what will not work.
    ///
    /// `MCP_HTTP_HOST` names the bind address and `MCP_HTTP_PORT` its port;
    /// unset, they are `127.0.0.1:8765`. A value that is set and wrong is a
    /// refusal naming the variable and the value, never a silent fallback: a
    /// typo'd bind address that fell back to loopback would leave an operator
    /// waiting for a handshake that never arrives, and a blank port would
    /// look like an unset one to the code that replaced it.
    ///
    /// `MCP_HTTP_HOST` is read but cannot fail on its own: a value that is not a
    /// literal IP is a name, and a name the operator's network resolves is a
    /// legitimate bind address. So the value is carried to
    /// [`HttpEndpoint::resolve`], which is where a name either resolves to
    /// address(es) or is refused with the value named.
    pub fn from_env() -> Result<Self, String> {
        Self::from_values(env_lossy("MCP_HTTP_HOST"), env_lossy("MCP_HTTP_PORT"))
    }

    /// The endpoint the operator asked for, over the VALUES rather than over
    /// the environment.
    ///
    /// The split exists because the default is a load-bearing claim — "unset
    /// binds loopback" is what makes a misconfigured deployment safe — and a
    /// test that reads the real environment cannot pin it: the test inherits
    /// whatever `MCP_HTTP_HOST` the shell happens to carry, so it asserts the
    /// ambient value while claiming to assert the default. Measured: with
    /// `MCP_HTTP_HOST=0.0.0.0` in the environment, the old test failed with
    /// `left: 0.0.0.0:8765, right: 127.0.0.1:8765` — a false red about the
    /// code, caused by the environment.
    ///
    /// [`HttpEndpoint::from_env`] is the thin shell around this, and it reads
    /// the two variables and hands them here. Both halves agree because there
    /// is one implementation of the rules.
    pub fn from_values(host: Option<String>, port: Option<String>) -> Result<Self, String> {
        let host = parse_host(
            host.as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
        )?;
        let port = match port {
            Some(value) => parse_port(&value)?,
            None => 8765,
        };
        let name = match &host {
            Host::Name(name) => Some(name.clone()),
            Host::Ip(_) => None,
        };
        let addresses = Self::resolve(host, port)?;
        Ok(Self {
            allowed_hosts: allowed_hosts_for(name.as_deref(), &addresses),
            addresses,
        })
    }

    /// Turn a host and port into every address to bind.
    ///
    /// A literal IP is one address. A name goes through `ToSocketAddrs`, which
    /// resolves it with the operating system's resolver — `localhost`, a
    /// container name, a LAN name — and **every** address it returns is bound,
    /// not just the first: a dual-stack name that resolves to both `::1` and
    /// `127.0.0.1` must answer on both, and a name with several A records must
    /// answer on each, or a client that resolved the other one gets a connection
    /// refused. A name that resolves to nothing is a refusal naming the value,
    /// because a bind address that cannot be resolved cannot be bound and the
    /// listener would otherwise fail with the OS's own message.
    ///
    /// Split out so a test can exercise the refusal without a listener.
    fn resolve(host: Host, port: u16) -> Result<Vec<SocketAddr>, String> {
        match host {
            Host::Ip(ip) => Ok(vec![SocketAddr::new(ip, port)]),
            Host::Name(name) => {
                let mut found: Vec<SocketAddr> = Vec::new();
                for address in (name.as_str(), port)
                    .to_socket_addrs()
                    .map_err(|_| bad_host(&name, port))?
                {
                    // A resolver may repeat an address with another between, and
                    // binding the second copy would fail the whole startup.
                    if !found.contains(&address) {
                        found.push(address);
                    }
                }
                if found.is_empty() {
                    return Err(bad_host(&name, port));
                }
                Ok(found)
            }
        }
    }

    /// The first address, for the startup line and for callers that want one.
    pub fn address(&self) -> SocketAddr {
        self.addresses[0]
    }

    /// Every address this endpoint binds, in resolver order.
    pub fn addresses(&self) -> &[SocketAddr] {
        &self.addresses
    }

    /// The `Host` authorities rmcp will serve. Empty means "any", and is
    /// therefore returned as an explicit empty list rather than by omission.
    pub fn allowed_hosts(&self) -> &[String] {
        &self.allowed_hosts
    }

    /// Build rmcp's server config with this endpoint's `allowed_hosts` applied.
    ///
    /// Every other field is rmcp's own default, so a change there is upstream's
    /// business rather than a second copy to keep in step. `allowed_hosts` is
    /// the one field that must not be: see [`allowed_hosts_for`].
    pub fn rmcp_config(
        &self,
    ) -> rmcp::transport::streamable_http_server::StreamableHttpServerConfig {
        rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
            .with_allowed_hosts(self.allowed_hosts.clone())
            .with_max_request_body_bytes(MAX_REQUEST_BODY_BYTES)
    }
}

/// The session manager the HTTP transport serves from.
///
/// The idle timeout is stated here rather than inherited so an upstream
/// default change cannot lift it: an abandoned session is reaped after
/// [`SESSION_IDLE`], whatever rmcp ships next.
pub fn session_manager() -> LocalSessionManager {
    let mut manager = LocalSessionManager::default();
    manager.session_config.keep_alive = Some(SESSION_IDLE);
    manager
}

/// What the session-cap middleware counts.
#[derive(Debug)]
pub struct SessionCapState {
    manager: Arc<LocalSessionManager>,
    in_flight: AtomicUsize,
    max: usize,
}

impl SessionCapState {
    pub fn new(manager: Arc<LocalSessionManager>, max: usize) -> Self {
        Self {
            manager,
            in_flight: AtomicUsize::new(0),
            max,
        }
    }
}

/// Releases one in-flight sessionless POST on drop, including cancellation.
struct InFlightGuard {
    state: Arc<SessionCapState>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.state.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The router the HTTP transport serves: the rmcp service under the session
/// cap.
///
/// One `LocalSessionManager` is shared by the service and the middleware
/// via `Arc`, so the count the middleware reads is the manager the service
/// creates sessions in. Tests drive this same router with a small `max`.
pub fn router<S>(
    service: StreamableHttpService<S, LocalSessionManager>,
    manager: Arc<LocalSessionManager>,
    max_sessions: usize,
) -> axum::Router
where
    S: rmcp::ServerHandler + Send + 'static,
{
    let state = Arc::new(SessionCapState::new(manager, max_sessions));
    // The last layer runs first: a body has arrived in full before its request
    // takes a session slot, so an unfinished one cannot hold a slot.
    axum::Router::new()
        .nest_service(HTTP_PATH, service)
        .layer(axum::middleware::from_fn_with_state(state, cap_sessions))
        .layer(axum::middleware::from_fn_with_state(
            BODY_TIMEOUT,
            read_body,
        ))
}

/// Read a POST body in full, within a size and a time.
///
/// This comes before rmcp's own checks, so a refused `Host` is answered once the
/// body is here. The refusal itself does not change.
async fn read_body(
    axum::extract::State(within): axum::extract::State<Duration>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.method() != http::Method::POST {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let read = axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES);
    match tokio::time::timeout(within, read).await {
        Ok(Ok(bytes)) => {
            let request = axum::extract::Request::from_parts(parts, bytes.into());
            next.run(request).await
        }
        // By its text, as the type belongs to a crate this one does not depend on.
        Ok(Err(error)) if error.to_string() == "length limit exceeded" => refuse(
            http::StatusCode::PAYLOAD_TOO_LARGE,
            "the request body is over 4 MiB\n",
        ),
        Ok(Err(_)) => refuse(
            http::StatusCode::BAD_REQUEST,
            "the request body could not be read\n",
        ),
        Err(_) => refuse(
            http::StatusCode::REQUEST_TIMEOUT,
            "the request body did not arrive in time\n",
        ),
    }
}

/// A one-line plain-text refusal.
fn refuse(status: http::StatusCode, message: &'static str) -> axum::response::Response {
    let mut response = axum::response::Response::new(message.into());
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

async fn cap_sessions(
    axum::extract::State(state): axum::extract::State<Arc<SessionCapState>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // As rmcp reads it: an id that is not text is no id, and opens a session.
    let names_a_session = request
        .headers()
        .get(http::header::HeaderName::from_static("mcp-session-id"))
        .is_some_and(|id| id.to_str().is_ok());
    let sessionless_post = request.method() == http::Method::POST && !names_a_session;
    if !sessionless_post {
        return next.run(request).await;
    }
    // Reserve before reading the session count, so a burst cannot overshoot:
    // every admitted-or-refused POST is counted from this moment until its
    // guard drops after `next.run` returns or is cancelled.
    state.in_flight.fetch_add(1, Ordering::SeqCst);
    let _guard = InFlightGuard {
        state: Arc::clone(&state),
    };
    let sessions = state.manager.sessions.read().await.len();
    let in_flight = state.in_flight.load(Ordering::SeqCst);
    if sessions + in_flight > state.max {
        let mut response = refuse(
            http::StatusCode::SERVICE_UNAVAILABLE,
            "too many sessions; retry later\n",
        );
        response.headers_mut().insert(
            http::header::RETRY_AFTER,
            http::HeaderValue::from_static("30"),
        );
        return response;
    }
    next.run(request).await
}

/// A bind address that parsed, and is therefore either a literal IP or a name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Host {
    Ip(IpAddr),
    Name(String),
}

/// `MCP_HTTP_HOST`, defaulting to loopback.
///
/// A value that parses as an IP is the address; anything else is a name the
/// operator's network may still resolve, so it is carried as-is and refused at
/// `HttpEndpoint::resolve`, where the value can be named.
///
/// One shape is refused here instead: a `host:port` pair. The variable name
/// reads like a full address and operators set `127.0.0.1:8765` into it, which
/// is a `SocketAddr` and not a host — carrying it as a name would make the
/// resolver look up the literal string `127.0.0.1:8765` and refuse with a
/// message about a name that does not resolve, which names the wrong mistake.
/// The port belongs to `MCP_HTTP_PORT`, and saying so is the whole point.
fn parse_host(value: Option<String>) -> Result<Host, String> {
    let Some(value) = value else {
        return Ok(Host::Ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    };
    // Not left to the resolver: a wildcard DNS zone answers for any name.
    if let Some(refusal) = crate::config::utf8_refusal("MCP_HTTP_HOST", &value) {
        return Err(refusal);
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Ok(Host::Ip(ip));
    }
    if value.parse::<SocketAddr>().is_ok() {
        return Err(format!(
            "MCP_HTTP_HOST is {value:?}, which is a host and a port together. \
             MCP_HTTP_HOST names the address alone — use MCP_HTTP_PORT for the port"
        ));
    }
    if value.starts_with('[') && value.ends_with(']') {
        return Err(format!(
            "MCP_HTTP_HOST is {value:?}, which is an address in brackets. \
             Write the address without brackets, and put the port in MCP_HTTP_PORT."
        ));
    }
    // A scoped link-local address (`fe80::1%eth0`) is not an `IpAddr`, but the
    // resolver takes it, so it stays a name.
    if value.contains(':') && !value.contains('%') {
        return Err(format!(
            "MCP_HTTP_HOST is {value:?}, which is a host and a port together. \
             MCP_HTTP_HOST names the address alone — use MCP_HTTP_PORT for the port"
        ));
    }
    Ok(Host::Name(value))
}

/// The port rule, over the value rather than over the environment.
///
/// A variable that is set and blank is a refusal, not an absence: blank
/// trims to nothing, which would otherwise look like an unset variable to the
/// code that replaced it. Split out the way [`parse_host`] is, so the rule is
/// testable without writing a process-global variable — which a test in this
/// binary must not do, because other tests here read the environment.
fn parse_port(value: &str) -> Result<u16, String> {
    value.trim().parse::<u16>().map_err(|_| bad_port(value))
}

fn bad_host(name: &str, port: u16) -> String {
    format!(
        "MCP_HTTP_HOST is \"{name}\", which is not an IP address and does not \
         resolve to one at \":{port}\". Set it to an IP address (127.0.0.1, \
         0.0.0.0, ::, or a specific interface address), to a name this host can \
         resolve, or unset it to bind 127.0.0.1."
    )
}

fn bad_port(value: &str) -> String {
    format!(
        "MCP_HTTP_PORT is \"{value}\", which is not a port. Set it to a number \
         between 0 and 65535 (0 asks the kernel for a free port and is announced \
         as the port it chose), or unset it to use 8765."
    )
}

/// Every `Host` authority this bind address serves.
///
/// rmcp validates the inbound `Host` header against this list and answers a
/// request it does not recognise with `403 Forbidden: Host header is not
/// allowed`. It has no way to know which address a connection arrived on, so
/// the list has to be built at startup from the one thing that does know: the
/// address the operator told us to bind.
///
/// Four cases, and the last is the reason this is a list rather than a
/// constant:
///
///  - **Loopback.** `localhost`, `127.0.0.1` and `::1` — rmcp's own default,
///    and the only names a client reaching this host can legitimately use.
///  - **A specific interface address.** That address, plus `localhost`: a client
///    that connects to `192.168.1.50:8791` must send that in `Host`, and a
///    client that reaches it as `localhost` is still a client on this host.
///  - **A name.** The addresses it resolves to, as above, plus the name itself:
///    a client told to use `nas.local` sends `nas.local`.
///  - **`0.0.0.0` / `::`.** Binding every interface means the address the
///    request arrived on is not knowable here, so **every host is allowed** —
///    the list is empty, which is exactly what rmcp's `disable_allowed_hosts`
///    means and is not recommended for a public deployment. This is the
///    operator's explicit choice, it is printed at startup, and it is recorded
///    as a Divergence in `docs/divergences.md`. No other case opens the server
///    to a name it was not told to serve.
fn allowed_hosts_for(name: Option<&str>, addresses: &[SocketAddr]) -> Vec<String> {
    // `localhost` is always served: a client that reaches this host by name is
    // a client on this host, whatever the listener was bound to.
    let mut allowed = vec!["localhost".to_string()];
    // Every interface was bound if any address is unspecified, so the address a
    // request arrived on is not knowable here and rmcp's empty list is the only
    // correct answer.
    if addresses
        .iter()
        .any(|address| address.ip().to_canonical().is_unspecified())
    {
        return Vec::new();
    }
    if let Some(name) = name.filter(|name| *name != "localhost") {
        allowed.push(name.to_string());
    }
    for address in addresses {
        let ip = address.ip();
        // The loopback of the bound family only: a client on the other stack
        // could not have reached this listener, so granting its loopback as a
        // Host header grants nothing — and granting nothing keeps the list a
        // statement about what was bound.
        let loopback = match ip {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.to_string(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.to_string(),
        };
        for name in [ip.to_string(), loopback] {
            if !allowed.contains(&name) {
                allowed.push(name);
            }
        }
    }
    allowed
}

impl Transport {
    /// Parse a `--transport` / `MCP_TRANSPORT` value.
    ///
    /// Anything else is a refusal rather than a silent default: a typo that
    /// quietly served stdio would leave an agent waiting for an HTTP handshake
    /// that never comes.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stdio" => Ok(Self::Stdio),
            "http" => Ok(Self::Http),
            other => Err(format!(
                "unknown transport \"{other}\". Expected `stdio` or `http`. \
                 Set MCP_TRANSPORT or pass --transport."
            )),
        }
    }
}

/// `--transport stdio|http` if given, otherwise `MCP_TRANSPORT`, otherwise
/// stdio. The argument wins: a caller who passed a flag meant it.
///
/// `-h` and `--help` are not transports; they are answered by [`usage`] and
/// asked about before this runs. Everything else is a refusal: this server has
/// no other flags, and accepting one would be a promise to honour it.
pub fn select_transport<I: Iterator<Item = String>>(args: I) -> Result<Transport, String> {
    let mut flag = None;
    let mut iter = args;
    while let Some(arg) = iter.next() {
        if arg == "--transport" {
            // A flag with no value is a refusal, not an empty transport name.
            // A following flag is not a value either: `--transport --help` is
            // the caller asking for help, not naming a transport `--help`.
            let value = iter
                .next()
                .ok_or_else(|| "--transport needs a value: `stdio` or `http`.".to_string())?;
            if value.starts_with('-') {
                return Err(format!(
                    "--transport needs a value: `stdio` or `http`, not \"{value}\"."
                ));
            }
            flag = Some(value);
        } else if let Some(value) = arg.strip_prefix("--transport=") {
            flag = Some(value.to_string());
        } else {
            return Err(format!(
                "unexpected argument \"{arg}\". This server takes --transport stdio|http and nothing else."
            ));
        }
    }
    let value = match flag {
        Some(value) => value,
        None => env_lossy("MCP_TRANSPORT").unwrap_or_else(|| "stdio".to_string()),
    };
    Transport::parse(&value)
}

/// The usage message, for a caller that wants to print it itself.
///
/// Stated here rather than in `main.rs` because it is the same text
/// [`select_transport`] refuses with, and two copies of the flag surface would
/// be two things to update.
pub fn usage() -> &'static str {
    concat!(
        "bases-mcp — an MCP server that resolves Obsidian Bases to markdown\n",
        "\n",
        "One binary, one vault, two transports:\n",
        "\n",
        "  --transport stdio   one client over stdin/stdout (the default)\n",
        "  --transport http    any number of clients over Streamable HTTP (SSE)\n",
        "\n",
        "  MCP_TRANSPORT=stdio|http   same choice, without a flag\n",
        "\n",
        "The vault is chosen by the environment, never by a flag. See\n",
        "BASES_MCP_VAULT and the BASES_MCP_WEBDAV_* variables in\n",
        "docs/tooling.md, README.md and .env.schema.\n",
        "\n",
        "HTTP transport only:\n",
        "\n",
        "  MCP_HTTP_HOST    bind address (default 127.0.0.1). A name rmcp will\n",
        "                   accept is derived from it: a specific address is\n",
        "                   served on that address, and 0.0.0.0 serves any Host.\n",
        "  MCP_HTTP_PORT    bind port (default 8765)\n",
        "\n",
        "  The endpoint is http://HOST:PORT/mcp\n",
        "  A refused host or port names the variable and the value.\n",
    )
}

pub fn wants_help<I: Iterator<Item = String>>(args: I) -> bool {
    args.into_iter().any(|arg| arg == "-h" || arg == "--help")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args<'a>(values: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
        values.iter().map(|value| (*value).to_string())
    }

    #[test]
    fn the_http_limits_are_stated_rather_than_inherited() {
        assert_eq!(MAX_REQUEST_BODY_BYTES, 4 * 1024 * 1024);
        assert_eq!(SESSION_IDLE, Duration::from_secs(300));
        assert_eq!(MAX_SESSIONS, 256);

        let endpoint = HttpEndpoint::from_values(None, None).expect("absent is loopback");
        assert_eq!(
            endpoint.rmcp_config().max_request_body_bytes,
            MAX_REQUEST_BODY_BYTES,
            "the body cap reaches rmcp's config"
        );
        assert_eq!(
            session_manager().session_config.keep_alive,
            Some(SESSION_IDLE),
            "the idle timeout reaches the session config"
        );
    }

    #[tokio::test]
    async fn a_body_that_never_finishes_is_refused_in_time() {
        use tower::ServiceExt;
        let app = axum::Router::new()
            .route("/", axum::routing::post(|| async { "reached" }))
            .layer(axum::middleware::from_fn_with_state(
                Duration::from_millis(50),
                read_body,
            ));
        let post = |body| {
            axum::extract::Request::builder()
                .method("POST")
                .uri("/")
                .body(body)
                .expect("a request builds")
        };
        let stalled = axum::body::Body::from_stream(futures::stream::pending::<
            Result<&'static [u8], std::io::Error>,
        >());
        let response = app.clone().oneshot(post(stalled)).await.expect("answers");
        assert_eq!(response.status(), http::StatusCode::REQUEST_TIMEOUT);
        let broken = axum::body::Body::from_stream(futures::stream::iter([
            Ok::<_, std::io::Error>(&b"half"[..]),
            Err(std::io::Error::other("the client went away")),
        ]));
        let response = app.clone().oneshot(post(broken)).await.expect("answers");
        assert_eq!(response.status(), http::StatusCode::BAD_REQUEST);
        let response = app.oneshot(post("done".into())).await.expect("answers");
        assert_eq!(response.status(), http::StatusCode::OK);
    }

    #[test]
    fn the_two_transports_parse_and_a_typo_is_refused() {
        assert_eq!(Transport::parse("stdio").unwrap(), Transport::Stdio);
        assert_eq!(Transport::parse("HTTP").unwrap(), Transport::Http);
        assert_eq!(Transport::parse(" http ").unwrap(), Transport::Http);
        let refusal = Transport::parse("htp").expect_err("a typo is not a transport");
        assert!(
            refusal.contains("htp"),
            "the refusal names what it saw: {refusal}"
        );
    }

    #[test]
    fn an_unknown_argument_is_refused_by_name() {
        let refusal = select_transport(args(&["--port", "8080"])).expect_err("no such flag");
        assert!(
            refusal.contains("--port"),
            "the refusal names the flag: {refusal}"
        );
    }

    #[test]
    fn the_default_endpoint_binds_loopback_and_serves_its_own_names() {
        // Over the VALUES, not over the environment. This test asserts the
        // DEFAULT — "unset binds loopback", which is the control that makes a
        // misconfigured deployment safe — and the environment is not the
        // default: it carries whatever `MCP_HTTP_HOST` the shell happened to
        // export. Read the environment and the test asserts the ambient value
        // while claiming to assert the default; measured, with
        // `MCP_HTTP_HOST=0.0.0.0` exported, it failed with
        // `left: 0.0.0.0:8765, right: 127.0.0.1:8765` — a false red about
        // the code, caused by the shell.
        let endpoint = HttpEndpoint::from_values(None, None).expect("an absent value is loopback");
        assert_eq!(
            endpoint.address(),
            SocketAddr::from(([127, 0, 0, 1], 8765)),
            "unset is 127.0.0.1:8765"
        );
        let mut names = endpoint.allowed_hosts().to_vec();
        names.sort();
        // Loopback is IPv4 here, so the IPv4 loopback is served and the IPv6 one
        // is not: the other stack could not have reached this listener.
        assert_eq!(names, ["127.0.0.1", "localhost"]);
    }

    #[test]
    fn a_specific_bind_address_is_served_on_that_address() {
        // This test cannot set MCP_HTTP_HOST: the environment is process-global
        // and other tests in this binary read it. `allowed_hosts_for` is the
        // pure half of the same rule, so it is what is asserted here; the
        // environment half is covered end to end by tests/http_transport.rs,
        // which spawns the binary with a real MCP_HTTP_HOST.
        let bound = SocketAddr::from(([192, 168, 1, 50], 8791));
        let endpoint = HttpEndpoint {
            addresses: vec![bound],
            allowed_hosts: allowed_hosts_for(None, &[bound]),
        };
        assert!(
            endpoint
                .allowed_hosts()
                .contains(&"192.168.1.50".to_string()),
            "the bound address is accepted in a Host header: {:?}",
            endpoint.allowed_hosts()
        );
        assert!(
            endpoint.allowed_hosts().contains(&"localhost".to_string()),
            "localhost still reaches a bound specific address: {:?}",
            endpoint.allowed_hosts()
        );
        assert!(
            !endpoint
                .allowed_hosts()
                .contains(&"192.168.1.99".to_string()),
            "another address does not: {:?}",
            endpoint.allowed_hosts()
        );
    }

    #[test]
    fn binding_every_interface_allows_every_host_and_says_so() {
        let bound = SocketAddr::from(([0, 0, 0, 0], 8765));
        let endpoint = HttpEndpoint {
            addresses: vec![bound],
            allowed_hosts: allowed_hosts_for(None, &[bound]),
        };
        assert!(
            endpoint.allowed_hosts().is_empty(),
            "0.0.0.0 serves any Host, which rmcp spells as an empty list: {:?}",
            endpoint.allowed_hosts()
        );
    }

    #[test]
    fn a_resolvable_name_binds_and_a_name_that_does_not_resolve_is_refused() {
        // `localhost` is the name the review named: it must resolve, not be
        // refused. The refusal case is a name nothing resolves.
        let addresses = HttpEndpoint::resolve(Host::Name("localhost".to_string()), 8765)
            .expect("localhost resolves");
        assert!(
            addresses.iter().any(|address| address.ip().is_loopback()),
            "localhost resolves to a loopback address: {addresses:?}"
        );

        let refusal = HttpEndpoint::resolve(Host::Name("no-such-host.invalid".to_string()), 8765)
            .expect_err("a name nothing resolves is a refusal");
        assert!(
            refusal.contains("MCP_HTTP_HOST"),
            "the refusal names the variable: {refusal}"
        );
        assert!(
            refusal.contains("no-such-host.invalid"),
            "the refusal names the value: {refusal}"
        );
    }

    #[test]
    fn a_name_with_several_addresses_resolves_to_all_of_them() {
        // The reason `resolve` returns a slice rather than one address: a
        // dual-stack name must bind both stacks, or a client that resolved the
        // other one is refused.
        let addresses = HttpEndpoint::resolve(Host::Name("localhost".to_string()), 8765)
            .expect("localhost resolves");
        assert!(
            !addresses.is_empty(),
            "localhost resolves to at least one address: {addresses:?}"
        );
        assert!(
            addresses.iter().all(|address| address.ip().is_loopback()),
            "every address of `localhost` is loopback: {addresses:?}"
        );
        let unique: std::collections::HashSet<_> = addresses.iter().collect();
        assert_eq!(
            addresses.len(),
            unique.len(),
            "no address is returned twice: {addresses:?}"
        );
    }

    #[test]
    fn a_host_and_port_together_is_refused_rather_than_resolved_as_a_name() {
        // The variable reads like a full address, so `127.0.0.1:8765` is the
        // mistake operators make. Carried as a name it would be looked up as a
        // hostname and refused with a message about a name that does not
        // resolve — which names the wrong mistake.
        let refusal = parse_host(Some("127.0.0.1:8765".to_string()))
            .expect_err("a host and a port is not a host");
        assert!(
            refusal.contains("MCP_HTTP_PORT"),
            "the refusal names where the port belongs: {refusal}"
        );
        assert!(
            refusal.contains("127.0.0.1:8765"),
            "the refusal names the value: {refusal}"
        );
    }

    #[test]
    fn an_ipv6_host_with_port_is_refused_too() {
        let refusal = parse_host(Some("[::1]:8765".to_string()))
            .expect_err("an ipv6 host and a port is not a host");
        assert!(refusal.contains("MCP_HTTP_PORT"), "{refusal}");
    }

    #[test]
    fn a_name_with_a_port_is_refused_like_a_host_and_port_pair() {
        let refusal = parse_host(Some("localhost:8765".to_string()))
            .expect_err("a name with a port is not a host");
        assert!(
            refusal.contains("MCP_HTTP_PORT"),
            "the refusal names where the port belongs: {refusal}"
        );
        assert!(
            refusal.contains("localhost:8765"),
            "the refusal names the value: {refusal}"
        );
    }

    #[test]
    fn a_bracketed_address_is_refused_with_a_hint_to_drop_the_brackets() {
        let refusal =
            parse_host(Some("[::1]".to_string())).expect_err("brackets are not an address");
        assert!(
            refusal.contains("without brackets"),
            "the refusal hints at the fix: {refusal}"
        );
        assert!(refusal.contains("[::1]"), "{refusal}");
    }

    #[test]
    fn a_mangled_host_is_refused_before_it_is_resolved() {
        let refusal = parse_host(Some("ho\u{FFFD}st".to_string())).expect_err("not a name");
        assert_eq!(refusal, "MCP_HTTP_HOST is not valid UTF-8.");
    }

    #[test]
    fn a_scoped_link_local_address_is_left_to_the_resolver() {
        assert!(matches!(
            parse_host(Some("fe80::1%eth0".to_string())),
            Ok(Host::Name(name)) if name == "fe80::1%eth0"
        ));
    }

    #[test]
    fn an_ipv4_mapped_wildcard_is_every_interface_too() {
        let bound: SocketAddr = "[::ffff:0.0.0.0]:8765".parse().expect("a mapped wildcard");
        assert!(
            allowed_hosts_for(None, &[bound]).is_empty(),
            "an IPv4-mapped wildcard allows every Host: {:?}",
            allowed_hosts_for(None, &[bound])
        );
    }

    #[test]
    fn a_bare_name_is_a_name_and_a_bare_ip_is_an_ip() {
        assert!(matches!(
            parse_host(Some("localhost".to_string())),
            Ok(Host::Name(_))
        ));
        assert!(matches!(
            parse_host(Some("127.0.0.1".to_string())),
            Ok(Host::Ip(_))
        ));
        assert!(matches!(parse_host(None), Ok(Host::Ip(_))));
    }

    #[test]
    fn the_loopback_of_the_bound_family_is_allowed_and_the_other_is_not() {
        let v4 = allowed_hosts_for(None, &[SocketAddr::from(([192, 168, 1, 50], 8791))]);
        assert!(v4.contains(&"127.0.0.1".to_string()), "{v4:?}");
        assert!(!v4.contains(&"::1".to_string()), "{v4:?}");

        let v6 = allowed_hosts_for(
            None,
            &[SocketAddr::from(([0xfd00, 0, 0, 0, 0, 0, 0, 1], 8791))],
        );
        assert!(v6.contains(&"::1".to_string()), "{v6:?}");
        assert!(!v6.contains(&"127.0.0.1".to_string()), "{v6:?}");
    }

    #[test]
    fn a_name_the_server_is_bound_by_is_served_as_a_host() {
        let bound = SocketAddr::from(([192, 168, 1, 50], 8791));
        let allowed = allowed_hosts_for(Some("nas.local"), &[bound]);
        assert_eq!(
            allowed,
            ["localhost", "nas.local", "192.168.1.50", "127.0.0.1"]
        );

        let wildcard = SocketAddr::from(([0, 0, 0, 0], 8791));
        assert!(allowed_hosts_for(Some("nas.local"), &[wildcard]).is_empty());

        let endpoint = HttpEndpoint::from_values(Some("LOCALHOST".to_string()), None)
            .expect("the loopback name resolves");
        assert!(
            endpoint.allowed_hosts().contains(&"LOCALHOST".to_string()),
            "the configured name reaches the list: {:?}",
            endpoint.allowed_hosts()
        );
    }

    #[test]
    fn a_blank_port_is_refused_rather_than_defaulted() {
        // `filled` is the rule `config::parse_config` applies to a selector, so
        // the blank case is exercised here rather than by a subprocess: the
        // refusal text is the same code path.
        //
        // Over the value, not over the environment. `MCP_HTTP_PORT` is
        // process-global, and this binary's other tests read it — the test
        // above asserts that an unset environment is loopback:8765 — so a test
        // that set it would be racing them. `parse_port` is the half that
        // holds the rule, the way `config`'s `Env` map is the half that holds
        // that parse.
        let refusal = parse_port("   ").expect_err("a blank port is not an absence");
        assert!(
            refusal.contains("MCP_HTTP_PORT"),
            "names the variable: {refusal}"
        );
    }

    /// A blank `MCP_HTTP_HOST` is the DEFAULT, not a refusal.
    ///
    /// The rule is the same one `config::parse_config` applies to a backend
    /// selector — a variable that is set and blank is an error — but here the
    /// blank case cannot be an error, because the default IS the safe one: a
    /// blank bind address means "unset", and unset binds loopback. Treating it
    /// as an error would refuse a deployment that a blank line in an env file
    /// made indistinguishable from an unset one.
    ///
    /// What it must NOT be is a NAME: a blank host carried as `Host::Name("")`
    /// would be resolved by the operating system, and some resolvers answer an
    /// empty name with the wildcard address. That would turn a typo into a
    /// listener on every interface — the exact failure the loopback default
    /// exists to prevent.
    #[test]
    fn a_blank_host_is_the_default_and_never_a_name() {
        let endpoint = HttpEndpoint::from_values(Some("   ".to_string()), None)
            .expect("a blank host is an absent host");
        assert_eq!(
            endpoint.address(),
            SocketAddr::from(([127, 0, 0, 1], 8765)),
            "a blank host binds loopback, like an absent one"
        );
        assert!(
            !endpoint.address().ip().is_unspecified(),
            "a blank host never becomes a wildcard bind: {}",
            endpoint.address()
        );
    }

    /// The default does not depend on the environment, and neither does the
    /// refusal.
    ///
    /// This is the property that makes the default a CONTROL rather than a
    /// hope: whatever the shell exports, an unset variable means loopback. The
    /// two halves are asserted together because they are the two answers to
    /// the same question — what does this server bind when nobody says
    /// otherwise.
    #[test]
    fn the_default_is_the_default_whatever_the_environment_says() {
        // The value half, over the values.
        let absent = HttpEndpoint::from_values(None, None).expect("absent is loopback");
        let blank =
            HttpEndpoint::from_values(Some("  ".to_string()), None).expect("blank is absent");
        assert_eq!(
            absent.address(),
            blank.address(),
            "a blank host and an absent host are the same endpoint"
        );
        assert_eq!(
            absent.address().ip(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        );

        // The environment half: `from_env` reads the two variables and hands
        // them to the same implementation, so the shell can only ever change
        // the answer through the values it actually exports. A refusal is a
        // refusal whatever is exported too.
        let refusal = HttpEndpoint::from_values(Some("not-an-address".to_string()), None)
            .expect_err("a name that resolves to nothing is refused");
        assert!(
            refusal.contains("MCP_HTTP_HOST"),
            "the refusal names the variable: {refusal}"
        );
    }
}
