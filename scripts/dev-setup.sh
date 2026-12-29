#!/usr/bin/env bash
# What a new machine needs before `just parity` can run, printed as a checklist.
#
# The Obsidian CLI cannot register a vault: `obsidian help` offers `vault`,
# `vaults` and `open`, and nothing that adds one to the registry. So the last
# step is a manual one, and this script's job is to make it obvious rather than
# to hide it behind a flag that does nothing.
#
# Exit codes: 0 the testing vault is registered; 1 the CLI is absent;
# 2 the vault query failed (is Obsidian running?); 3 the query worked but the
# testing vault is not registered.
set -uo pipefail

# A wedged CLI must not hang this script. macOS has no `timeout`; there, wait.
bounded() {
	if command -v timeout >/dev/null 2>&1; then
		timeout 20 "$@"
	else
		"$@"
	fi
}

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
vault_path="$repo_root/test/vault"
obsidian_bin="${OBSIDIAN_BIN:-obsidian}"

print_other_configuration() {
	echo
	echo "Other configuration"
	echo "==================="
	echo
	echo "  Copy .env.schema to .env.local and edit it for anything machine-specific."
	echo "  .env.local is gitignored; .env.schema is committed."
	echo "  varlock load --agent validates it; varlock run -- bases-mcp injects it."
}

echo "Obsidian CLI gates"
echo "==================="
echo

cli_found=""
if [[ "$obsidian_bin" == */* ]]; then
	[[ -f "$obsidian_bin" && -x "$obsidian_bin" ]] && cli_found="$obsidian_bin"
else
	cli_found="$(command -v "$obsidian_bin" 2>/dev/null || true)"
fi

if [[ -n "$cli_found" ]]; then
	echo "  CLI binary    $cli_found"
	echo "  CLI version   $(bounded "$obsidian_bin" version 2>/dev/null || echo 'unavailable')"
else
	echo "  CLI binary    NOT FOUND"
	echo
	echo "  The CLI ships with the Obsidian installer, not the app. Install the"
	echo "  1.12+ installer, then re-run this script."
	print_other_configuration
	exit 1
fi

# Run the query once and reuse it: a second run can answer differently, and a
# pipe would hide the exit status behind the last command in it.
vaults_output=""
vaults_status=0
vaults_output="$(bounded "$obsidian_bin" vaults 2>&1)" || vaults_status=$?

# The CLI exits 0 with a dead bridge and prints an error line, so the exit
# status alone cannot tell a failed query from an empty vault list.
query_failed=0
if [[ "$vaults_status" -ne 0 ]]; then
	query_failed=1
elif [[ -z "${vaults_output//[[:space:]]/}" ]]; then
	query_failed=1
elif grep -qiE '^[[:space:]]*error([[:space:]:]|$)' <<<"$vaults_output"; then
	query_failed=1
fi

if [[ "$query_failed" -ne 0 ]]; then
	echo "  vaults        ${vaults_output:-unavailable}"
	echo
	echo "  That means the vault QUERY failed; is Obsidian running?"
	echo "  Open Obsidian, then re-run this script."
	print_other_configuration
	exit 2
fi

vaults_flat="$(printf '%s' "$vaults_output" | tr '\n' ' ')"
echo "  vaults        $vaults_flat"
echo

if grep -qxF vault <<<"$vaults_output"; then
	echo "  The testing vault is registered as 'vault'."
	print_other_configuration
	exit 0
else
	echo "  The testing vault is NOT registered. Add it in Obsidian:"
	echo
	echo "      Settings -> Vaults -> Manage vaults -> Open folder as vault"
	echo "      $vault_path"
	echo
	echo "  Then re-run this script to confirm."
	print_other_configuration
	exit 3
fi
