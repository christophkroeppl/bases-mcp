#!/usr/bin/env bash
# Drive the same tools over stdio and over HTTP and compare the answers.
#
# Not just the schema: the actual tool bodies, including the query pipeline,
# the note projection and the error envelope.
#
# Invoked by `just probe-tool-bodies`. Everything is resolved relative to this
# script, so the probe works from any worktree and any checkout.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck disable=SC1091
source "$HERE/lib/probe.sh"

probe_init 8794
WORK="$probe_work"
PORT="$probe_port"

TOOL_CALLS=(
	'{"name":"resolve_base","arguments":{"base":"Tickets.base","context":"Root Ticket.md","format":"markdown"}}'
	'{"name":"resolve_base","arguments":{"base":"Tickets.base","context":"Root Ticket.md","format":"json"}}'
	'{"name":"resolve_base","arguments":{"base":"Tickets.base","context":"Root Ticket.md","format":"json","includeAllFormulas":true}}'
	'{"name":"get_note","arguments":{"path":"Root Project.md"}}'
	'{"name":"get_note","arguments":{"path":"Root Project.md","raw":true}}'
	'{"name":"backlinks","arguments":{"path":"Root Project.md"}}'
	'{"name":"resolve_base","arguments":{"base":"Nope.base"}}'
)

{
	printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"p","version":"0"}}}'
	printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
	id=1
	for call in "${TOOL_CALLS[@]}"; do
		id=$((id + 1))
		printf '{"jsonrpc":"2.0","id":%d,"method":"tools/call","params":%s}\n' "$id" "$call"
	done
} >"$WORK/stdio.in"
probe_run_stdio "$WORK/bodies.stdio" "$WORK/stdio.err" "$WORK/stdio.in"

probe_start_http
probe_http_handshake "$WORK/bodies.headers" -
SID="$probe_sid"

# One request per call, so a failure names the call that failed.
: >"$WORK/bodies.http"
id=1
for call in "${TOOL_CALLS[@]}"; do
	id=$((id + 1))
	probe_curl "tools/call id=$id $call" -X POST "http://127.0.0.1:$PORT/mcp" \
		-H 'Content-Type: application/json' \
		-H 'Accept: application/json, text/event-stream' \
		-H "Mcp-Session-Id: $SID" \
		-d "{\"jsonrpc\":\"2.0\",\"id\":$id,\"method\":\"tools/call\",\"params\":$call}" \
		>"$WORK/bodies.http.one"
	tr -d '\r' <"$WORK/bodies.http.one" | grep '^data: {' | sed 's/^data: //' >>"$WORK/bodies.http" || true
done

probe_stop_http

python_status=0
python3 - "$WORK" "${#TOOL_CALLS[@]}" <<'PY' || python_status=$?
import json, sys

work = sys.argv[1]
ok = True

def fail(message):
    global ok
    print(message)
    ok = False

def by_id(name):
    out = {}
    for line in open(f"{work}/{name}"):
        line = line.strip()
        if not line:
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError as exc:
            fail(f"{name}: unparseable line: {exc}")
            continue
        if not isinstance(message, dict) or "id" not in message:
            fail(f"{name}: message without id: {line[:200]}")
            continue
        if message["id"] in out:
            fail(f"{name}: duplicate answer for id {message['id']}")
        out[message["id"]] = message
    return out

std = by_id("bodies.stdio")
http = by_id("bodies.http")

# An empty capture has no differences in it. A server that never answered must
# not pass for two that agree.
expected = set(range(2, int(sys.argv[2]) + 2))
for name, got in (("stdio", std), ("http", http)):
    if not got:
        fail(f"{name}: captured nothing")
    missing = sorted((expected - {1}) - set(got))
    extra = sorted(set(got) - expected - {1})
    if missing:
        fail(f"{name}: no answer for ids {missing}")
    if extra:
        fail(f"{name}: unexpected answers for ids {extra}")
if std and http and (set(std) - {1}) != (set(http) & expected):
    fail(f"id sets differ: stdio {sorted(set(std) - {1})} vs http {sorted(set(http) - {1})} -> expected {sorted(expected)}")

for id in sorted(expected):
    s, h = std.get(id), http.get(id)
    if s is None:
        continue
    if h is None:
        fail(f"id {id}: MISSING over HTTP")
        continue
    if s != h:
        fail(f"id {id}: DIFFERS")
        print("  stdio:", json.dumps(s)[:400])
        print("  http :", json.dumps(h)[:400])
    else:
        result = s.get("result") if isinstance(s, dict) else None
        if not isinstance(result, dict):
            # A failed tool still answers with a result. A protocol error on both
            # sides means that no tool ran, and agreeing on that proves nothing.
            fail(f"id {id}: no result on either side (error={s.get('error')!r})")
            continue
        content = result.get("structuredContent")
        summary = content.get("health", "?") if isinstance(content, dict) else "?"
        print(f"id {id}: identical (health={summary})")

print("RESULT:", "PASS" if ok else "FAIL")
sys.exit(0 if ok else 1)
PY

if [[ "$python_status" -ne 0 ]]; then
	sed -n '1,20p' "$WORK/stdio.err" >&2
	exit "$python_status"
fi
exit 0
