#!/usr/bin/env bash
# Tests for the scripts themselves: the failure paths, with stub commands on
# PATH and stub binaries, so this runs fast with no built binary and no
# Obsidian. One line per case; exits non-zero if any case fails.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
HOOK="$ROOT/.githooks/post-checkout"

# A pre-commit hook exports GIT_* of its own; none of that may leak in here.
while IFS= read -r _name; do
	unset "$_name"
done < <(compgen -e GIT_ || true)
unset BASES_MCP_ALLOW_SKIP OBSIDIAN_BIN PROBE_PORT PROBE_TIMEOUT CARGO_TARGET_DIR

export GIT_CONFIG_GLOBAL=/dev/null
export GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME="test-scripts"
export GIT_AUTHOR_EMAIL="test-scripts@example.invalid"
export GIT_COMMITTER_NAME="test-scripts"
export GIT_COMMITTER_EMAIL="test-scripts@example.invalid"

TROOT="$(mktemp -d "${TMPDIR:-/tmp}/test-scripts.XXXXXX")"
trap 'rm -rf "$TROOT"' EXIT

passed=0
failed=0

case_run() {
	local name="$1"
	shift
	local out="$TROOT/case.out"
	: >"$out"
	if "$@" >"$out" 2>&1; then
		echo "ok $name"
		passed=$((passed + 1))
	else
		echo "FAIL $name"
		sed 's/^/    /' "$out" | head -n 30
		failed=$((failed + 1))
	fi
}

assert_contains() {
	grep -Fq -- "$2" "$1" || {
		echo "expected output to contain: $2" >&2
		sed -n '1,30p' "$1" >&2
		return 1
	}
}

assert_not_contains() {
	if grep -Fq -- "$2" "$1"; then
		echo "expected output NOT to contain: $2" >&2
		sed -n '1,30p' "$1" >&2
		return 1
	fi
}

assert_eq() {
	[[ "$1" == "$2" ]] || {
		echo "expected [$2], got [$1]" >&2
		return 1
	}
}

assert_absent() {
	[[ ! -e "$1" && ! -L "$1" ]] || {
		echo "expected nothing at $1" >&2
		return 1
	}
}

free_port() {
	python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

# ── post-checkout hook ───────────────────────────────────────────────

HOOK_DEST="$TROOT/hookrepo"
BARE_ROOT="$HOOK_DEST/repo"
BARE_GIT="$BARE_ROOT/.git"
WT="$BARE_ROOT/main"
HOOK_OUT="$TROOT/hook.out"
HOOK_STATUS=0

build_hook_repo() {
	local dest="$1" relative="${2:-0}"
	mkdir -p "$dest/repo"
	git init --bare -b main "$dest/repo/.git" >/dev/null 2>&1 || return 1
	local seed="$dest/seed"
	git init -b main "$seed" >/dev/null 2>&1 || return 1
	printf 'context\n' >"$seed/CONTEXT.md"
	printf 'notes\n' >"$seed/notes.txt"
	git -C "$seed" add . >/dev/null 2>&1 || return 1
	git -C "$seed" commit -qm seed >/dev/null 2>&1 || return 1
	git -C "$seed" push -q "$dest/repo/.git" 'HEAD:refs/heads/main' >/dev/null 2>&1 || return 1
	git --git-dir="$dest/repo/.git" worktree add "$dest/repo/main" main >/dev/null 2>&1 || return 1
	# Written by hand, as git only writes relative paths from 2.48 on.
	if [[ "$relative" == "1" ]]; then
		printf '../../../main/.git\n' >"$dest/repo/.git/worktrees/main/gitdir"
	fi
}

reset_hook_root() {
	local path
	for path in CONTEXT.md AGENTS.md REAL.md evil escape nested.md ESCAPE; do
		rm -f "$BARE_ROOT/$path"
	done
	rm -rf "$BARE_ROOT/sub" "$BARE_ROOT/nope"
	rm -f "$WT/.wt-symlinks.json" "$WT/ESCAPE"
	find "$BARE_ROOT" -maxdepth 2 -name '.post-checkout.tmp.*' -delete 2>/dev/null
	return 0
}

run_hook() {
	# As git runs it: no GIT_DIR/GIT_COMMON_DIR/GIT_WORK_TREE in the
	# environment, and the working directory is the worktree.
	(cd "$WT" && env -u GIT_DIR -u GIT_COMMON_DIR -u GIT_WORK_TREE "$HOOK" deadbeef deadbeef 1) >"$HOOK_OUT" 2>&1
	HOOK_STATUS=$?
}

assert_hook_status_zero() {
	assert_eq "$HOOK_STATUS" "0" || {
		echo "hook exited $HOOK_STATUS" >&2
		sed -n '1,30p' "$HOOK_OUT" >&2
		return 1
	}
}

no_tmp_links_left() {
	local leftovers
	leftovers="$(find "$BARE_ROOT" -name '.post-checkout.tmp.*' 2>/dev/null)"
	[[ -z "$leftovers" ]] || {
		echo "temporary links left behind: $leftovers" >&2
		return 1
	}
}

hook_absolute_from() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "/etc/passwd", "to": "evil"}, {"from": "CONTEXT.md"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "absolute path" || return 1
	assert_contains "$HOOK_OUT" "/etc/passwd" || return 1
	assert_absent "$BARE_ROOT/evil" || return 1
	[[ -L "$BARE_ROOT/CONTEXT.md" ]] || {
		echo "valid link was not created" >&2; return 1
	}
	assert_contains "$HOOK_OUT" "1 link(s)" || return 1
}

hook_dotdot_to() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": "../escape"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "'..' component" || return 1
	assert_contains "$HOOK_OUT" "../escape" || return 1
	assert_absent "$HOOK_DEST/escape" || return 1
	assert_absent "$BARE_ROOT/../escape" || return 1
}

hook_dotgit_to() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": ".git/evil"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "is .git or inside it" || return 1
	assert_absent "$BARE_GIT/evil" || return 1
}

hook_nested_to() {
	reset_hook_root
	mkdir -p "$BARE_ROOT/sub"
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": "sub/nested.md"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	[[ -L "$BARE_ROOT/sub/nested.md" ]] || {
		echo "nested link was not created" >&2; return 1
	}
	assert_eq "$(readlink "$BARE_ROOT/sub/nested.md")" "../main/CONTEXT.md" || return 1
	assert_eq "$(cat "$BARE_ROOT/sub/nested.md")" "context" || return 1
	no_tmp_links_left || return 1
}

hook_nested_from_lands_at_the_root() {
	reset_hook_root
	mkdir -p "$WT/docs"
	echo nested >"$WT/docs/nested.md"
	echo '{"links": [{"from": "docs/nested.md"}]}' >"$WT/.wt-symlinks.json"
	run_hook
	assert_hook_status_zero || return 1
	assert_eq "$(readlink "$BARE_ROOT/nested.md")" "main/docs/nested.md" || return 1
}

hook_nested_parent_missing() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": "nope/nested.md"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "parent directory of 'nope/nested.md' does not exist" || return 1
	assert_absent "$BARE_ROOT/nope" || return 1
}

hook_from_escapes_worktree() {
	reset_hook_root
	ln -s /etc/hostname "$WT/ESCAPE"
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "ESCAPE", "to": "escaped"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "resolves outside" || return 1
	assert_absent "$BARE_ROOT/escaped" || return 1
}

hook_atomic_replace_and_unchanged() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	[[ -L "$BARE_ROOT/CONTEXT.md" ]] || {
		echo "link was not created" >&2; return 1
	}
	local inode_before
	inode_before="$(stat -c %i "$BARE_ROOT/CONTEXT.md")"
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "unchanged" || return 1
	assert_contains "$HOOK_OUT" "0 link(s)" || return 1
	assert_eq "$(stat -c %i "$BARE_ROOT/CONTEXT.md")" "$inode_before" || return 1
	ln -sf /nonexistent-target "$BARE_ROOT/CONTEXT.md"
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "1 link(s)" || return 1
	assert_eq "$(cat "$BARE_ROOT/CONTEXT.md")" "context" || return 1
	no_tmp_links_left || return 1
}

hook_parent_symlinked_into_git() {
	reset_hook_root
	ln -s .git/hooks "$BARE_ROOT/sub"
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": "sub/post-merge"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "is inside .git" || return 1
	assert_absent "$BARE_GIT/hooks/post-merge" || return 1
}

hook_control_character_and_nested_git() {
	reset_hook_root
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": ".\u0000./escape"}, {"from": "CONTEXT.md", "to": "sub/.GIT"}, {"from": ".git", "to": "evil"}, {"from": "\ud800"}, {"from": "CONTEXT.md"}]}
JSON
	mkdir -p "$BARE_ROOT/sub"
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "control character" || return 1
	assert_contains "$HOOK_OUT" "not valid Unicode" || return 1
	[[ -L "$BARE_ROOT/CONTEXT.md" ]] || return 1
	assert_absent "$HOOK_DEST/escape" || return 1
	assert_absent "$BARE_ROOT/sub/.GIT" || return 1
	assert_absent "$BARE_ROOT/evil" || return 1
}

hook_real_file_left_alone() {
	reset_hook_root
	printf 'mine\n' >"$BARE_ROOT/REAL.md"
	cat >"$WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md", "to": "REAL.md"}]}
JSON
	run_hook
	assert_hook_status_zero || return 1
	assert_contains "$HOOK_OUT" "not a symlink" || return 1
	assert_eq "$(cat "$BARE_ROOT/REAL.md")" "mine" || return 1
	[[ ! -L "$BARE_ROOT/REAL.md" ]] || {
		echo "real file was replaced by a link" >&2; return 1
	}
}

REL_DEST="$TROOT/hookrepo-relative"
REL_BARE_ROOT="$REL_DEST/repo"
REL_WT="$REL_BARE_ROOT/main"

hook_relative_gitdir() {
	local meta_gitdir="$REL_BARE_ROOT/.git/worktrees/main/gitdir"
	local recorded
	recorded="$(cat "$meta_gitdir" 2>/dev/null)"
	[[ "$recorded" != /* ]] || {
		echo "test setup: gitdir is not relative: $recorded" >&2; return 1
	}
	cat >"$REL_WT/.wt-symlinks.json" <<'JSON'
{"links": [{"from": "CONTEXT.md"}]}
JSON
	(cd "$REL_WT" && env -u GIT_DIR -u GIT_COMMON_DIR -u GIT_WORK_TREE "$HOOK" deadbeef deadbeef 1) >"$HOOK_OUT" 2>&1
	HOOK_STATUS=$?
	assert_hook_status_zero || return 1
	[[ -L "$REL_BARE_ROOT/CONTEXT.md" ]] || {
		echo "link via relative gitdir was not created" >&2
		sed -n '1,30p' "$HOOK_OUT" >&2; return 1
	}
}

if ! build_hook_repo "$HOOK_DEST" 0; then
	echo "FAIL hook-setup"
	exit 1
fi
if ! build_hook_repo "$REL_DEST" 1; then
	echo "FAIL hook-setup-relative"
	exit 1
fi

case_run hook-absolute-from hook_absolute_from
case_run hook-dotdot-to hook_dotdot_to
case_run hook-dotgit-to hook_dotgit_to
case_run hook-nested-to hook_nested_to
case_run hook-nested-from-lands-at-the-root hook_nested_from_lands_at_the_root
case_run hook-nested-parent-missing hook_nested_parent_missing
case_run hook-from-escapes-worktree hook_from_escapes_worktree
case_run hook-atomic-replace-and-unchanged hook_atomic_replace_and_unchanged
case_run hook-parent-symlinked-into-git hook_parent_symlinked_into_git
case_run hook-control-character-and-nested-git hook_control_character_and_nested_git
case_run hook-real-file-left-alone hook_real_file_left_alone
case_run hook-relative-gitdir hook_relative_gitdir

# ── check-versions ───────────────────────────────────────────────────

CV_OUT="$TROOT/check-versions.out"
CV_STATUS=0

run_check_versions() {
	(cd "$TROOT" && "$ROOT/scripts/check-versions.sh" "$1") >"$CV_OUT" 2>&1
	CV_STATUS=$?
}

cv_dir() {
	local dir="$TROOT/cv-$1"
	mkdir -p "$dir"
	printf '%s' "$dir"
}

check_versions_match() {
	local dir
	dir="$(cv_dir match)"
	cat >"$dir/Cargo.toml" <<'EOF'
[package]
name = "bases-mcp"
rust-version = "1.99"
# version = "9.9.9"
version="0.1.0" # pinned
EOF
	cat >"$dir/Cargo.lock" <<'EOF'
[[package]]
name = "bases-mcp"
version = "0.1.0"
EOF
	run_check_versions "$dir"
	assert_eq "$CV_STATUS" "0" || {
		sed -n '1,30p' "$CV_OUT" >&2; return 1
	}
	assert_contains "$CV_OUT" "agree at 0.1.0" || return 1
}

check_versions_mismatch() {
	local dir
	dir="$(cv_dir mismatch)"
	cat >"$dir/Cargo.toml" <<'EOF'
[package]
name = "bases-mcp"
version = "0.2.0"
EOF
	cat >"$dir/Cargo.lock" <<'EOF'
[[package]]
name = "bases-mcp"
version = "0.1.0"
EOF
	run_check_versions "$dir"
	assert_eq "$CV_STATUS" "1" || {
		sed -n '1,30p' "$CV_OUT" >&2; return 1
	}
	assert_contains "$CV_OUT" "Cargo.toml says 0.2.0 but Cargo.lock says 0.1.0" || return 1
}

check_versions_borrowed() {
	local dir
	dir="$(cv_dir borrowed)"
	cat >"$dir/Cargo.toml" <<'EOF'
[package]
name = "bases-mcp"
version = "0.1.0"
EOF
	cat >"$dir/Cargo.lock" <<'EOF'
[[package]]
name = "bases-mcp"
dependencies = ["other"]

[[package]]
name = "other"
version = "9.9.9"
EOF
	run_check_versions "$dir"
	assert_eq "$CV_STATUS" "1" || {
		sed -n '1,30p' "$CV_OUT" >&2; return 1
	}
	assert_contains "$CV_OUT" "could not read a version" || return 1
	assert_not_contains "$CV_OUT" "agree at 9.9.9" || return 1
}

check_versions_missing() {
	local dir
	dir="$(cv_dir missing)"
	cat >"$dir/Cargo.toml" <<'EOF'
[package]
name = "bases-mcp"
EOF
	cat >"$dir/Cargo.lock" <<'EOF'
[[package]]
name = "bases-mcp"
version = "0.1.0"
EOF
	run_check_versions "$dir"
	assert_eq "$CV_STATUS" "1" || {
		sed -n '1,30p' "$CV_OUT" >&2; return 1
	}
	assert_contains "$CV_OUT" "could not read a version" || return 1
}

check_versions_any_directory() {
	local out="$TROOT/cv-anywhere.out"
	local status=0
	(cd "$TROOT" && "$ROOT/scripts/check-versions.sh") >"$out" 2>&1 || status=$?
	assert_eq "$status" "0" || {
		sed -n '1,30p' "$out" >&2; return 1
	}
	assert_contains "$out" "agree at" || return 1
}

case_run check-versions-match check_versions_match
case_run check-versions-mismatch check_versions_mismatch
case_run check-versions-borrowed-version check_versions_borrowed
case_run check-versions-missing check_versions_missing
case_run check-versions-runs-from-any-directory check_versions_any_directory

# ── dev-setup ────────────────────────────────────────────────────────

DS_OUT="$TROOT/dev-setup.out"
DS_STATUS=0
DS_STUB_DIR="$TROOT/dev-setup-bin"
mkdir -p "$DS_STUB_DIR"
cat >"$DS_STUB_DIR/obsidian" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
	version) echo "1.12.0-stub" ;;
	vaults)
		case "${OBSIDIAN_STUB_MODE:-registered}" in
			registered) printf 'vault\nother\n' ;;
			unregistered) printf 'othervault\n' ;;
			deadbridge) echo "Error: bridge is not connected" ;;
			empty) ;;
			nonzero) echo "nope" >&2; exit 7 ;;
		esac
		;;
esac
EOF
chmod +x "$DS_STUB_DIR/obsidian"

run_dev_setup() {
	local mode="$1" bin="$2"
	DS_STATUS=0
	OBSIDIAN_BIN="$bin" OBSIDIAN_STUB_MODE="$mode" "$ROOT/scripts/dev-setup.sh" >"$DS_OUT" 2>&1 || DS_STATUS=$?
}

dev_setup_absent() {
	run_dev_setup registered "/nonexistent/obsidian"
	assert_eq "$DS_STATUS" "1" || {
		sed -n '1,30p' "$DS_OUT" >&2; return 1
	}
	assert_contains "$DS_OUT" "NOT FOUND" || return 1
	assert_contains "$DS_OUT" "Other configuration" || return 1
}

dev_setup_query_failed() {
	local mode
	for mode in deadbridge empty nonzero; do
		run_dev_setup "$mode" "$DS_STUB_DIR/obsidian"
		assert_eq "$DS_STATUS" "2" || {
			echo "mode $mode" >&2
			sed -n '1,30p' "$DS_OUT" >&2; return 1
		}
		assert_contains "$DS_OUT" "the vault QUERY failed; is Obsidian running?" || return 1
		assert_contains "$DS_OUT" "Other configuration" || return 1
	done
}

dev_setup_unregistered() {
	run_dev_setup unregistered "$DS_STUB_DIR/obsidian"
	assert_eq "$DS_STATUS" "3" || {
		sed -n '1,30p' "$DS_OUT" >&2; return 1
	}
	assert_contains "$DS_OUT" "NOT registered" || return 1
	assert_contains "$DS_OUT" "Other configuration" || return 1
}

dev_setup_registered() {
	run_dev_setup registered "$DS_STUB_DIR/obsidian"
	assert_eq "$DS_STATUS" "0" || {
		sed -n '1,30p' "$DS_OUT" >&2; return 1
	}
	assert_contains "$DS_OUT" "registered as 'vault'" || return 1
	assert_contains "$DS_OUT" "Other configuration" || return 1
}

case_run dev-setup-cli-absent-exit-1 dev_setup_absent
case_run dev-setup-query-failed-exit-2 dev_setup_query_failed
case_run dev-setup-unregistered-exit-3 dev_setup_unregistered
case_run dev-setup-registered-exit-0 dev_setup_registered

# ── container-suite ──────────────────────────────────────────────────

make_container_toolbin() {
	local dir="$1" with_helpers="${2:-0}"
	mkdir -p "$dir"
	local tool
	for tool in bash awk dirname basename cat head sort grep sed tr timeout env; do
		if command -v "$tool" >/dev/null 2>&1; then
			ln -sf "$(command -v "$tool")" "$dir/$tool"
		fi
	done
	cat >"$dir/id" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
	-u) echo 1000 ;;
	-un) echo testuser ;;
	*) echo 1000 ;;
esac
EOF
	cat >"$dir/podman" <<'EOF'
#!/usr/bin/env bash
echo "stub podman must not be reached" >&2
exit 99
EOF
	printf '#!/usr/bin/env bash\necho Linux\n' >"$dir/uname"
	if [[ "$with_helpers" == "1" ]]; then
		printf '#!/usr/bin/env bash\nexit 0\n' >"$dir/newuidmap"
		printf '#!/usr/bin/env bash\nexit 0\n' >"$dir/newgidmap"
	fi
	chmod +x "$dir/id" "$dir/podman" "$dir/uname" "$dir/newuidmap" "$dir/newgidmap" 2>/dev/null
	return 0
}

container_without_newuidmap() {
	local toolbin="$TROOT/container-bin"
	make_container_toolbin "$toolbin" 0
	local out="$TROOT/container.out"
	local status=0
	PATH="$toolbin" "$BASH" "$ROOT/scripts/container-suite.sh" >"$out" 2>&1 || status=$?
	assert_eq "$status" "1" || {
		sed -n '1,40p' "$out" >&2; return 1
	}
	assert_contains "$out" "newuidmap" || return 1
	assert_contains "$out" "shadow-utils" || return 1
	assert_contains "$out" "/etc/subuid" || return 1
	assert_contains "$out" "keep-id" || return 1
}

container_without_subid_entry() {
	local toolbin="$TROOT/container-bin-subid" etc="$TROOT/subid-etc" out="$TROOT/container-subid.out"
	local status=0
	make_container_toolbin "$toolbin" 1
	mkdir -p "$etc"
	PATH="$toolbin" BASES_MCP_SUBID_DIR="$etc" "$BASH" "$ROOT/scripts/container-suite.sh" >"$out" 2>&1 || status=$?
	assert_eq "$status" "1" || return 1
	assert_contains "$out" "needs a subuid entry for testuser" || return 1
	# Half a mapping is no mapping.
	echo "testuser:100000:65536" >"$etc/subuid"
	status=0
	PATH="$toolbin" BASES_MCP_SUBID_DIR="$etc" "$BASH" "$ROOT/scripts/container-suite.sh" >"$out" 2>&1 || status=$?
	assert_eq "$status" "1" || return 1
	assert_contains "$out" "needs a subgid entry for testuser" || return 1
	# With both, the script gets as far as podman.
	echo "1000:100000:65536" >"$etc/subgid"
	PATH="$toolbin" BASES_MCP_SUBID_DIR="$etc" "$BASH" "$ROOT/scripts/container-suite.sh" >"$out" 2>&1
	assert_contains "$out" "stub podman must not be reached" || return 1
	# Entries that only NSS knows.
	rm "$etc/subuid" "$etc/subgid"
	cat >"$toolbin/getsubids" <<'EOF'
#!/usr/bin/env bash
[[ "$*" == "testuser" || "$*" == "-g testuser" ]] && echo "0: testuser 100000 65536"
EOF
	chmod +x "$toolbin/getsubids"
	PATH="$toolbin" BASES_MCP_SUBID_DIR="$etc" "$BASH" "$ROOT/scripts/container-suite.sh" >"$out" 2>&1
	assert_contains "$out" "stub podman must not be reached" || return 1
}

case_run container-suite-without-newuidmap container_without_newuidmap
case_run container-suite-without-subid-entry container_without_subid_entry

# ── parity-if-up ─────────────────────────────────────────────────────

PIU_BIN="$TROOT/parity-bin"
mkdir -p "$PIU_BIN"
cat >"$PIU_BIN/cargo" <<'EOF'
#!/usr/bin/env bash
echo "stub cargo ALLOW_SKIP=${BASES_MCP_ALLOW_SKIP:-unset}"
EOF
cat >"$PIU_BIN/obsidian-up" <<'EOF'
#!/usr/bin/env bash
echo '[{"path":"AllNotes.base"}]'
EOF
cat >"$PIU_BIN/obsidian-dead" <<'EOF'
#!/usr/bin/env bash
echo "Error: bridge is not connected"
exit 0
EOF
chmod +x "$PIU_BIN/cargo" "$PIU_BIN/obsidian-up" "$PIU_BIN/obsidian-dead"

run_parity_if_up() {
	local out="$1" bin="$2" allow="${3:-}"
	(cd "$ROOT" && PATH="$PIU_BIN:$PATH" OBSIDIAN_BIN="$bin" env ${allow:+BASES_MCP_ALLOW_SKIP=1} just parity-if-up) >"$out" 2>&1
}

parity_skip_on_request() {
	local out="$TROOT/parity-request.out"
	run_parity_if_up "$out" "$PIU_BIN/obsidian-up" 1
	assert_contains "$out" "skipped on request" || return 1
	assert_not_contains "$out" "the CLI is not answering" || return 1
	assert_contains "$out" "stub cargo ALLOW_SKIP=1" || return 1
}

# The dead/up cases run in the repo root so just finds the justfile, and
# drop BASES_MCP_ALLOW_SKIP from the environment first.
parity_cli_dead_in_root() {
	local out="$TROOT/parity-dead.out"
	(cd "$ROOT" && env -u BASES_MCP_ALLOW_SKIP PATH="$PIU_BIN:$PATH" OBSIDIAN_BIN="$PIU_BIN/obsidian-dead" just parity-if-up) >"$out" 2>&1
	assert_contains "$out" "the CLI is not answering" || return 1
	assert_contains "$out" "stub cargo ALLOW_SKIP=1" || return 1
}

parity_cli_up_in_root() {
	local out="$TROOT/parity-up.out"
	(cd "$ROOT" && env -u BASES_MCP_ALLOW_SKIP PATH="$PIU_BIN:$PATH" OBSIDIAN_BIN="$PIU_BIN/obsidian-up" just parity-if-up) >"$out" 2>&1
	assert_contains "$out" "stub cargo ALLOW_SKIP=unset" || return 1
	assert_not_contains "$out" "skipped" || return 1
}

case_run parity-if-up-skipped-on-request parity_skip_on_request
case_run parity-if-up-cli-not-answering parity_cli_dead_in_root
case_run parity-if-up-cli-up parity_cli_up_in_root

# ── probes ───────────────────────────────────────────────────────────

make_probe_stub() {
	local dir="$1" mode="$2"
	mkdir -p "$dir/debug"
	cat >"$dir/stubserver.py" <<'PY'
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

class Handler(BaseHTTPRequestHandler):
    def _empty(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length) if length else b"{}"
        if len(sys.argv) > 2:
            answer = {"jsonrpc": "2.0", "id": json.loads(body).get("id"), "error": {"code": -32601, "message": "no"}}
            self.send_response(200)
            self.send_header("Mcp-Session-Id", "stub")
            self.end_headers()
            self.wfile.write(b"data: " + json.dumps(answer).encode() + b"\n\n")
            return
        self.send_response(204)
        self.end_headers()
    do_POST = _empty
    do_GET = _empty
    def log_message(self, *args):
        pass

server = HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler)
print(f"bases-mcp: listening on http://127.0.0.1:{sys.argv[1]}/mcp", file=sys.stderr, flush=True)
server.serve_forever()
PY
	cat >"$dir/debug/bases-mcp" <<EOF
#!/usr/bin/env bash
mode="$mode"
transport=""
while [[ \$# -gt 0 ]]; do
	case "\$1" in
		--transport) transport="\$2"; shift 2 ;;
		*) shift ;;
	esac
done
case "\$mode" in
	exits)
		echo "stub boom" >&2
		exit 3
		;;
	exits-http)
		if [[ "\$transport" == "http" ]]; then echo "stub boom" >&2; exit 3; else exit 0; fi
		;;
	errors)
		if [[ "\$transport" == "http" ]]; then
			here="\$(cd "\$(dirname "\$0")/.." && pwd)"
			exec python3 "\$here/stubserver.py" "\${MCP_HTTP_PORT:-8765}" errors
		fi
		python3 -c 'import json,sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" in m: print(json.dumps({"jsonrpc":"2.0","id":m["id"],"error":{"code":-32601,"message":"no"}}))'
		;;
	never)
		if [[ "\$transport" == "http" ]]; then exec sleep 30; else exit 0; fi
		;;
	nothing)
		if [[ "\$transport" == "http" ]]; then
			here="\$(cd "\$(dirname "\$0")/.." && pwd)"
			exec python3 "\$here/stubserver.py" "\${MCP_HTTP_PORT:-8765}"
		else
			exit 0
		fi
		;;
esac
EOF
	chmod +x "$dir/debug/bases-mcp"
}

run_probe() {
	local script="$1" stubdir="$2" port="$3" timeout_s="$4" out="$5"
	PROBE_PORT="$port" PROBE_TIMEOUT="$timeout_s" CARGO_TARGET_DIR="$stubdir" "$ROOT/scripts/$script" >"$out" 2>&1
}

probe_server_exits_at_once() {
	local stubdir="$TROOT/probe-exits"
	make_probe_stub "$stubdir" exits
	local out="$TROOT/probe-exits.out"
	local status=0
	run_probe probe-transport.sh "$stubdir" "$(free_port)" 2 "$out" || status=$?
	[[ "$status" -ne 0 ]] || {
		echo "probe passed against a server that exits at once" >&2; return 1
	}
	assert_contains "$out" "FAIL" || return 1
	assert_contains "$out" "stub boom" || return 1
}

probe_http_server_exits_at_once() {
	local stubdir="$TROOT/probe-exits-http" out="$TROOT/probe-exits-http.out" status=0
	make_probe_stub "$stubdir" exits-http
	run_probe probe-transport.sh "$stubdir" "$(free_port)" 10 "$out" || status=$?
	[[ "$status" -ne 0 ]] || return 1
	assert_contains "$out" "exited before it was ready" || return 1
	assert_contains "$out" "stub boom" || return 1
}

# Both sides agree, on the wrong thing: no tool ran.
probe_agreeing_errors_fail() {
	local stubdir="$TROOT/probe-errors" out="$TROOT/probe-errors.out" script status
	make_probe_stub "$stubdir" errors
	for script in probe-tool-bodies.sh probe-transport.sh; do
		status=0
		run_probe "$script" "$stubdir" "$(free_port)" 10 "$out" || status=$?
		[[ "$status" -ne 0 ]] || {
			sed -n '1,30p' "$out" >&2
			return 1
		}
		assert_contains "$out" "no result" || return 1
	done
}

probe_server_never_listens() {
	local stubdir="$TROOT/probe-never"
	make_probe_stub "$stubdir" never
	local out="$TROOT/probe-never.out"
	local status=0
	run_probe probe-tool-bodies.sh "$stubdir" "$(free_port)" 1 "$out" || status=$?
	[[ "$status" -ne 0 ]] || {
		echo "probe passed against a server that never listens" >&2; return 1
	}
	assert_contains "$out" "FAIL" || return 1
	assert_contains "$out" "listening" || return 1
}

probe_server_answers_nothing() {
	local stubdir="$TROOT/probe-nothing"
	make_probe_stub "$stubdir" nothing
	local out="$TROOT/probe-nothing.out"
	local status=0
	run_probe probe-transport.sh "$stubdir" "$(free_port)" 10 "$out" || status=$?
	[[ "$status" -ne 0 ]] || {
		echo "probe passed against a server that answers nothing" >&2; return 1
	}
	assert_contains "$out" "FAIL" || return 1
	assert_contains "$out" "Mcp-Session-Id" || return 1
}

probe_occupied_port_refused() {
	local stubdir="$TROOT/probe-occupied"
	make_probe_stub "$stubdir" never
	local hold="$TROOT/hold_port.py"
	cat >"$hold" <<'PY'
import socket
import sys
import time

sock = socket.socket()
sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
sock.bind(("127.0.0.1", 0))
sock.listen(1)
with open(sys.argv[1], "w") as handle:
    handle.write(str(sock.getsockname()[1]))
time.sleep(30)
PY
	local port_file="$TROOT/occupied.port"
	rm -f "$port_file"
	python3 "$hold" "$port_file" &
	local holder=$!
	local port=""
	local waited=0
	while [[ $waited -lt 50 ]]; do
		[[ -s "$port_file" ]] && break
		sleep 0.1
		waited=$((waited + 1))
	done
	port="$(cat "$port_file" 2>/dev/null)"
	local out="$TROOT/probe-occupied.out"
	local status=0
	if [[ -n "$port" ]]; then
		run_probe probe-tool-bodies.sh "$stubdir" "$port" 2 "$out" || status=$?
	fi
	kill "$holder" 2>/dev/null
	wait "$holder" 2>/dev/null
	[[ -n "$port" ]] || {
		echo "could not hold a port for the test" >&2; return 1
	}
	[[ "$status" -ne 0 ]] || {
		echo "probe passed on an occupied port" >&2; return 1
	}
	assert_contains "$out" "port $port is already in use" || return 1
	assert_not_contains "$out" "listening on http" || return 1
}

case_run probe-server-exits-at-once probe_server_exits_at_once
case_run probe-http-server-exits-at-once probe_http_server_exits_at_once
case_run probe-agreeing-errors-fail probe_agreeing_errors_fail
case_run probe-server-never-listens probe_server_never_listens
case_run probe-server-answers-nothing probe_server_answers_nothing
case_run probe-occupied-port-refused probe_occupied_port_refused

echo "test-scripts: $passed passed, $failed failed"
[[ "$failed" -eq 0 ]]
