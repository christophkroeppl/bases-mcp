#!/usr/bin/env bash
# Shared probe plumbing, sourced by probe-transport.sh and probe-tool-bodies.sh.
# One implementation so the two probes cannot drift on port handling, server
# lifetime, readiness, the handshake or curl failures.

probe_here=""
probe_bin=""
probe_work=""
probe_port=""
probe_http_pid=""
probe_sid=""
probe_timeout="${PROBE_TIMEOUT:-10}"

probe_show_stderr() {
	local file="$1"
	if [[ -f "$file" ]]; then
		sed -n '1,20p' "$file" >&2
	fi
}

probe_fail() {
	printf 'FAIL: %s\n' "$*" >&2
	if [[ -n "$probe_work" && -f "$probe_work/http.err" ]]; then
		probe_show_stderr "$probe_work/http.err"
	fi
	exit 1
}

probe_cleanup() {
	if [[ -n "$probe_http_pid" ]]; then
		kill "$probe_http_pid" 2>/dev/null
		wait "$probe_http_pid" 2>/dev/null
		probe_http_pid=""
	fi
	if [[ -n "$probe_work" && -d "$probe_work" ]]; then
		rm -rf "$probe_work"
	fi
}

probe_unset_server_env() {
	local name
	while IFS= read -r name; do
		unset "$name"
	done < <(compgen -e | grep -E '^(MCP_HTTP_HOST|MCP_TRANSPORT|MCP_AUDIT_LOG|BASES_MCP_WEBDAV_)' || true)
	unset MCP_HTTP_HOST MCP_TRANSPORT MCP_AUDIT_LOG MCP_AUDIT_LOG_MAX_MB
	unset BASES_MCP_WEBDAV_URL BASES_MCP_WEBDAV_USER BASES_MCP_WEBDAV_PASSWORD
}

probe_init() {
	local default_port="$1"
	probe_here="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
	if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
		if [[ "$CARGO_TARGET_DIR" == /* ]]; then
			probe_bin="$CARGO_TARGET_DIR/debug/bases-mcp"
		else
			probe_bin="$probe_here/$CARGO_TARGET_DIR/debug/bases-mcp"
		fi
	else
		probe_bin="$probe_here/target/debug/bases-mcp"
	fi
	probe_port="${PROBE_PORT:-$default_port}"
	probe_timeout="${PROBE_TIMEOUT:-10}"

	cd "$probe_here" || exit 1

	if [[ ! -x "$probe_bin" ]]; then
		echo "no debug binary at $probe_bin — run \`cargo build\` first" >&2
		exit 1
	fi

	if ! command -v ss >/dev/null 2>&1; then
		echo "FAIL: ss is required to check whether port $probe_port is free, but ss was not found on PATH" >&2
		exit 1
	fi
	if [[ -n "$(ss -ltnH "sport = :$probe_port" 2>/dev/null)" ]]; then
		echo "FAIL: port $probe_port is already in use — refusing to start the probe server on it" >&2
		exit 1
	fi

	probe_unset_server_env
	export BASES_MCP_VAULT="$probe_here/test/vault"

	probe_work="$(mktemp -d)" || exit 1
	trap probe_cleanup EXIT
}

probe_stop_http() {
	if [[ -n "$probe_http_pid" ]]; then
		kill "$probe_http_pid" 2>/dev/null
		wait "$probe_http_pid" 2>/dev/null
		probe_http_pid=""
	fi
}

probe_start_http() {
	MCP_HTTP_PORT="$probe_port" "$probe_bin" --transport http >"$probe_work/http.out" 2>"$probe_work/http.err" &
	probe_http_pid=$!

	local tenths
	tenths="$(awk -v t="$probe_timeout" 'BEGIN { n = int(t * 10); if (n < 1) n = 1; print n }')"
	local deadline=$tenths
	local waited=0
	while ((waited < deadline)); do
		if ! kill -0 "$probe_http_pid" 2>/dev/null; then
			echo "FAIL: HTTP server exited before it was ready" >&2
			probe_show_stderr "$probe_work/http.err"
			exit 1
		fi
		if grep -q "listening on" "$probe_work/http.err" 2>/dev/null; then
			return 0
		fi
		sleep 0.1
		waited=$((waited + 1))
	done
	echo "FAIL: HTTP server did not print its listening line within ${probe_timeout}s" >&2
	probe_show_stderr "$probe_work/http.err"
	exit 1
}

probe_curl() {
	local label="$1"
	shift
	if ! curl --fail-with-body --max-time 30 -sS "$@"; then
		echo "FAIL: curl $label failed" >&2
		probe_show_stderr "$probe_work/http.err"
		exit 1
	fi
}

# Handshake over HTTP. $1 is the headers file; $2, if given and not "-", is
# where the initialize body goes.
probe_http_handshake() {
	local headers_file="$1"
	local body_file="${2:--}"
	if [[ "$body_file" == "-" ]]; then
		probe_curl "initialize" -D "$headers_file" -o /dev/null -X POST "http://127.0.0.1:$probe_port/mcp" \
			-H 'Content-Type: application/json' \
			-H 'Accept: application/json, text/event-stream' \
			-d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"p","version":"0"}}}' >/dev/null
	else
		probe_curl "initialize" -D "$headers_file" -o "$body_file" -X POST "http://127.0.0.1:$probe_port/mcp" \
			-H 'Content-Type: application/json' \
			-H 'Accept: application/json, text/event-stream' \
			-d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"p","version":"0"}}}' >/dev/null
	fi
	probe_sid="$(tr -d '\r' <"$headers_file" | awk -F': ' 'tolower($1)=="mcp-session-id"{print $2}')"
	if [[ -z "$probe_sid" ]]; then
		echo "FAIL: no Mcp-Session-Id from initialize" >&2
		probe_show_stderr "$probe_work/http.err"
		exit 1
	fi
	probe_curl "notifications/initialized" -o /dev/null -X POST "http://127.0.0.1:$probe_port/mcp" \
		-H 'Content-Type: application/json' \
		-H 'Accept: application/json, text/event-stream' \
		-H "Mcp-Session-Id: $probe_sid" \
		-d '{"jsonrpc":"2.0","method":"notifications/initialized"}' >/dev/null
}

# Run the stdio server on $3 (input file), writing stdout to $1 and stderr to
# $2. A non-zero exit is a probe failure, because a server that dies mid-run
# can still leave plausible-looking partial answers behind.
probe_run_stdio() {
	local out_file="$1" err_file="$2" in_file="$3"
	if ! "$probe_bin" --transport stdio <"$in_file" >"$out_file" 2>"$err_file"; then
		echo "FAIL: stdio server exited non-zero" >&2
		probe_show_stderr "$err_file"
		exit 1
	fi
}
