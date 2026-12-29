#!/usr/bin/env bash
# The container cells: build the image from this tree, then drive it.
#
# FAILS when the image cannot be built or no OCI runtime can start a container.
# A "full" run that skipped the container cells would report a green suite that
# tested nothing, which is the failure this tier exists to prevent.
#
# Two probes, deliberately, because they answer different questions and only the
# second one is about this machine:
#
#   build   proves the image is well formed. It does NOT prove the runtime: a
#           fully cached build executes no RUN step and starts no container, so
#           it succeeds even on a host whose crun cannot start anything.
#   run     proves a container starts. `podman info` is not enough either -- it
#           answers happily with a crun that is too old, and the failure only
#           appears when a container actually starts.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

image="${BASES_MCP_CONTAINER_IMAGE:-localhost/bases-mcp:full}"
runc=/usr/bin/runc

die() {
	echo "container cells: $*" >&2
	exit 1
}

command -v podman >/dev/null || die "podman is not on PATH"

# Rootless podman cannot map more than one uid without the setuid helpers, and
# the image needs that mapping: it creates uid 1000 and apt drops privileges
# to it during the build. Fail here, where the remedy is one package, rather
# than with a build error that names neither. Linux only: elsewhere podman talks
# to a virtual machine that maps its own ids.
if [[ "$(uname -s)" == "Linux" && "$(id -u)" != "0" ]]; then
	missing_helpers=()
	command -v newuidmap >/dev/null 2>&1 || missing_helpers+=(newuidmap)
	command -v newgidmap >/dev/null 2>&1 || missing_helpers+=(newgidmap)
	current_user="$(id -un 2>/dev/null || echo "${USER:-unknown}")"
	current_uid="$(id -u)"
	if [[ "${#missing_helpers[@]}" -ne 0 ]]; then
		die "rootless podman needs newuidmap and newgidmap to map more than one uid. Not on PATH: ${missing_helpers[*]}. The image creates uid 1000 and apt drops privileges, so neither the build nor --userns=keep-id can work without them. Install the distribution's uidmap (Debian/Ubuntu) or shadow-utils (Fedora) package and make sure /etc/subuid and /etc/subgid have an entry for $current_user."
	fi
	subuid_file="${BASES_MCP_SUBUID_FILE:-/etc/subuid}"
	has_subuid_entry=0
	if [[ -f "$subuid_file" ]] && awk -F: -v user="$current_user" -v uid="$current_uid" '$1 == user || $1 == uid { found = 1 } END { exit !found }' "$subuid_file"; then
		has_subuid_entry=1
	fi
	if [[ "$has_subuid_entry" -eq 0 ]]; then
		getsubids_says_yes=0
		if command -v getsubids >/dev/null 2>&1; then
			getsubids_out="$(getsubids "$current_user" 2>/dev/null || true)"
			[[ -n "$getsubids_out" ]] && getsubids_says_yes=1
			if [[ "$getsubids_says_yes" -eq 0 ]]; then
				getsubids_out="$(getsubids "$current_uid" 2>/dev/null || true)"
				[[ -n "$getsubids_out" ]] && getsubids_says_yes=1
			fi
		fi
		if [[ "$getsubids_says_yes" -eq 0 ]]; then
			die "rootless podman needs a subuid entry for $current_user (uid $current_uid): none was found in $subuid_file, and getsubids does not provide sub-ids either (entries may come from NSS, which is why getsubids was asked). Add one, e.g. sudo usermod --add-subuids 100000-165535 $current_user and sudo usermod --add-subgids 100000-165535 $current_user, and make sure the matching entry exists in /etc/subgid too."
		fi
	fi
fi

podman_cmd=(podman)
runtime="${BASES_MCP_CONTAINER_RUNTIME:-}"
[[ -n "$runtime" ]] && podman_cmd+=(--runtime "$runtime")

build() { "$@" build -f Containerfile -t "$image" . >&2; }
starts() { "$@" run --rm --entrypoint /bin/true "$image" >/dev/null 2>&1; }
run_cells() {
	BASES_MCP_CONTAINER_IMAGE="$image" \
		BASES_MCP_CONTAINER_RUNTIME="$1" \
		cargo test --test container_matrix -- --ignored --test-threads=1
}

echo "container cells: building $image" >&2
if ! build "${podman_cmd[@]}"; then
	[[ -n "$runtime" ]] && die "the image did not build with $runtime"
	[[ -x "$runc" ]] || die "the image did not build"
	build podman --runtime "$runc" || die "the image did not build with the default runtime or $runc"
	podman_cmd=(podman --runtime "$runc")
	runtime="$runc"
fi

if ! starts "${podman_cmd[@]}"; then
	[[ -n "$runtime" ]] && die "no container starts from $image with $runtime"
	[[ -x "$runc" ]] || die "the image is built, but no container starts from it and $runc is absent"
	starts podman --runtime "$runc" ||
		die "the image is built, but no container starts from it with the default runtime or $runc"
	podman_cmd=(podman --runtime "$runc")
	runtime="$runc"
fi

[[ -n "$runtime" ]] && echo "container cells: the default OCI runtime cannot start a container; using $runtime" >&2
run_cells "$runtime"
