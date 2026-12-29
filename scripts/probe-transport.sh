#!/usr/bin/env bash
# Compare the MCP tool surface over stdio and over HTTP, byte for byte.
#
# Same vault, same binary, two transports. If the schemas differ, the
# requirement "identical over HTTP and stdio" is broken.
#
# Invoked by `just probe-transport`. Everything is resolved relative to this
# script, so the probe works from any worktree and any checkout without an
# author-specific path in it.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "$HERE/lib/probe.sh"

probe_init 8793
WORK="$probe_work"
PORT="$probe_port"

# The stdio run: one process, four messages, four answers.
{
	printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"p","version":"0"}}}'
	printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
	printf '%s\n' '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
	printf '%s\n' '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_bases","arguments":{}}}'
} >"$WORK/stdio.in"
probe_run_stdio "$WORK/stdio.out" "$WORK/stdio.err" "$WORK/stdio.in"

probe_start_http

probe_http_handshake "$WORK/http-init.headers" "$WORK/http-init.body"
SID="$probe_sid"

probe_curl "tools/list" -X POST "http://127.0.0.1:$PORT/mcp" \
	-H 'Content-Type: application/json' \
	-H 'Accept: application/json, text/event-stream' \
	-H "Mcp-Session-Id: $SID" \
	-d '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}' >"$WORK/http-tools.out"

probe_curl "tools/call list_bases" -X POST "http://127.0.0.1:$PORT/mcp" \
	-H 'Content-Type: application/json' \
	-H 'Accept: application/json, text/event-stream' \
	-H "Mcp-Session-Id: $SID" \
	-d '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_bases","arguments":{}}}' >"$WORK/http-call.out"

probe_stop_http

python_status=0
python3 - "$WORK" <<'PY' || python_status=$?
import json, sys

work = sys.argv[1]
ok = True

def fail(message):
    global ok
    print(f"FAIL: {message}")
    ok = False

def read(name):
    with open(f"{work}/{name}") as handle:
        return handle.read()

def stdio_by_id():
    by_id = {}
    for line in read("stdio.out").splitlines():
        if not line.strip():
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError as exc:
            fail(f"stdio: unparseable line: {exc}")
            continue
        if "id" not in message:
            continue
        if message["id"] in by_id:
            fail(f"stdio: duplicate answer for id {message['id']}")
        by_id[message["id"]] = message
    return by_id

def sse_data(path):
    """Pull the JSON-RPC payload out of a text/event-stream body."""
    for line in read(path).splitlines():
        line = line.rstrip("\r")
        if line.startswith("data: ") and line.strip() != "data:":
            payload = line[len("data: "):]
            if payload.startswith("{"):
                try:
                    return json.loads(payload)
                except json.JSONDecodeError as exc:
                    fail(f"{path}: unparseable payload: {exc}")
                    return None
    fail(f"no JSON-RPC payload in {path}")
    return None

def result_of(message, side, ident):
    if message is None:
        fail(f"{side} id {ident}: no message captured")
        return None
    if "result" not in message:
        fail(f"{side} id {ident}: no result (error={message.get('error')!r})")
        return None
    if not isinstance(message["result"], dict):
        fail(f"{side} id {ident}: the result is not an object")
        return None
    return message["result"]

std = stdio_by_id()
http_by_id = {}
for ident, path in ((1, "http-init.body"), (2, "http-tools.out"), (3, "http-call.out")):
    message = sse_data(path)
    if message is None:
        continue
    # Keyed by the id it carries, not by the one asked for: an answer to another
    # request must not pass for this one.
    if message.get("id") != ident:
        fail(f"http: {path} answers id {message.get('id')!r}, not {ident}")
    http_by_id[message.get("id")] = message

expected = {1, 2, 3}
for name, got in (("stdio", std), ("http", http_by_id)):
    if not got:
        fail(f"{name}: captured nothing")
    elif set(got) != expected:
        fail(f"{name}: ids {sorted(got, key=str)} are not the expected {sorted(expected)}")
if std and http_by_id and set(std) != set(http_by_id):
    fail(f"id sets differ: stdio {sorted(std)} vs http {sorted(http_by_id, key=str)}")

std_init = result_of(std.get(1), "stdio", 1)
http_init = result_of(http_by_id.get(1), "http", 1)

st = result_of(std.get(2), "stdio", 2)
ht = result_of(http_by_id.get(2), "http", 2)
if st is not None and ht is not None:
    st_tools = st.get("tools") if isinstance(st, dict) else None
    ht_tools = ht.get("tools") if isinstance(ht, dict) else None
    if not isinstance(st_tools, list) or not isinstance(ht_tools, list):
        fail("tools/list: result has no tools array on one side")
    elif [t.get("name") for t in st_tools] != [t.get("name") for t in ht_tools]:
        fail("tool names/order differ")
    else:
        for a, b in zip(st_tools, ht_tools):
            if a.get("inputSchema") != b.get("inputSchema"):
                fail(f"inputSchema differs for {a.get('name')}")
            if a.get("title") != b.get("title") or a.get("description") != b.get("description"):
                fail(f"title/description differ for {a.get('name')}")
        if ok:
            print(f"tools/list: {len(st_tools)} tools, names/order/schemas identical")

sc = result_of(std.get(3), "stdio", 3)
hc = result_of(http_by_id.get(3), "http", 3)
if sc is not None and hc is not None:
    if sc != hc:
        fail("tools/call list_bases differs")
    else:
        print("tools/call list_bases: identical result")

if std_init is not None and http_init is not None:
    for field in ("serverInfo", "capabilities", "protocolVersion"):
        if std_init.get(field) != http_init.get(field):
            fail(f"{field} differs")
    if ok:
        server = std_init.get("serverInfo") or {}
        print(f"initialize: protocolVersion/serverInfo/capabilities identical ({server.get('name')} {server.get('version')})")

print("RESULT:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
PY

if [[ "$python_status" -ne 0 ]]; then
	sed -n '1,20p' "$WORK/stdio.err" >&2
	exit "$python_status"
fi
exit 0
