#!/usr/bin/env bash
# Builds the release programs (on the builder when it can), installs the server as ~/.local/bin/agentflow and the client as
# ~/.local/bin/flow, hands the server flow and agentflow-builder for Macs and Windows (built on the builders
# when they're online), and (re)starts the user service. Also installs our own instance's daily backup
# (scripts/backup.py as ~/.local/bin/agentflow-backup, with a timer); it isn't in the packages.
# Run from a checkout on the server. Uses its own target dir and a memory cap (shared machine).
# On a Mac (D-328) it builds here, without a cap (a Mac has none to give), and the server runs as a
# launchd agent of this user (`agentflow launch-agent`); the daily backup's timer is Linux's only.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/agentflow-target}"
# The programs are built on the project's builder when it's online (the owner, 2026-11-17: "lets
# do 3 first as highest prio"): portable ones, for glibc 2.35 and newer with OpenSSL compiled in
# (cargo-zigbuild), so a builder with a newer system builds programs this machine runs. That needs
# `flow` with this project's token (AGENTFLOW_TOKEN_FILE). Otherwise, or with LOCAL=1, they're
# built here, with OpenSSL compiled in too: other machines get this `flow`, and theirs may have
# another libssl.
T=x86_64-unknown-linux-gnu
rel=""
# A Mac that is the server (D-328) builds here; the Mac programs for other Macs are then its own.
darwin=""
if [ "$(uname -s)" = Darwin ]; then darwin=1; fi
remote="" named=""
if [ -z "$darwin" ] && [ -n "${AGENTFLOW_TOKEN_FILE:-}" ] && command -v flow >/dev/null; then
  remote=1
  # Every job has a name (D-275); a flow from before names doesn't know --name yet.
  if flow remote --help 2>/dev/null | grep -q -- '--name'; then named=1; fi
fi
if [ -z "${LOCAL:-}" ] && [ -n "$remote" ]; then
  name=()
  if [ -n "$named" ]; then name=(--name "AgentFlow for a live install"); fi
  set +e
  flow remote "${name[@]}" --fetch "target/$T/release/agentflow" --fetch "target/$T/release/flow" --fetch "target/$T/release/agentflow-builder" \
    -- cargo zigbuild --release --locked --features vendored-openssl --target "$T.2.35"
  code=$?
  set -e
  case $code in
    0) rel="target/$T/release" ;;
    75 | 78) echo "no builder for this project online; building here" >&2 ;;
    *) echo "the build on the builder failed (exit $code); nothing was installed" >&2; exit "$code" ;;
  esac
fi
if [ -z "$rel" ] && [ -n "$darwin" ]; then
  cargo build --release --locked
  rel="$CARGO_TARGET_DIR/release"
elif [ -z "$rel" ]; then
  systemd-run --user --scope -q -p MemoryMax=6G -p MemorySwapMax=0 \
    cargo build --release --locked --features vendored-openssl -j "${JOBS:-2}"
  rel="$CARGO_TARGET_DIR/release"
fi
for bin in agentflow flow agentflow-builder; do
  "$rel/$bin" --version >/dev/null || { echo "$rel/$bin doesn't start here; nothing was installed" >&2; exit 1; }
done
# The programs for other systems (D-328, D-334): the server hands them out (the install scripts,
# flow update), if they're of its version. flow and agentflow-builder for Macs with Apple silicon
# are built on the Mac builder, MAC_BUILDER (the owner's spaceship by default); the ones for
# Windows on the project's own builder, with MinGW. Both at once. When one can't be built, the
# install goes on and those machines get no flow of this version. NO_MAC=1 and NO_WINDOWS=1 skip
# them.
M=aarch64-apple-darwin
W=x86_64-pc-windows-gnu
# others <what> <pid>: waits for a build; says why there's nothing when it failed.
others() {
  local code=0
  wait "$2" || code=$?
  case $code in
    0) return 0 ;;
    75 | 78) echo "warning: no builder online for $1; they get no flow of this version" >&2 ;;
    *) echo "warning: the build for $1 failed (exit $code); they get no flow of this version" >&2 ;;
  esac
  return 1
}
mac="" windows="" mac_pid="" windows_pid=""
if [ -n "$remote" ]; then
  if [ -z "${NO_MAC:-}" ]; then
    name=()
    if [ -n "$named" ]; then name=(--name "AgentFlow for Macs, for a live install"); fi
    flow remote --server "${MAC_BUILDER:-spaceship}" "${name[@]}" \
      --fetch "target/$M/release/flow" --fetch "target/$M/release/agentflow-builder" \
      -- cargo build --release --locked --target "$M" --bin flow --bin agentflow-builder &
    mac_pid=$!
  fi
  if [ -z "${NO_WINDOWS:-}" ]; then
    name=()
    if [ -n "$named" ]; then name=(--name "AgentFlow for Windows, for a live install"); fi
    flow remote "${name[@]}" --fetch "target/$W/release/flow.exe" --fetch "target/$W/release/agentflow-builder.exe" \
      -- sh -c "rustup target add $W && cargo build --release --locked --target $W --bin flow --bin agentflow-builder" &
    windows_pid=$!
  fi
  if [ -n "$mac_pid" ] && others Macs "$mac_pid"; then mac=1; fi
  if [ -n "$windows_pid" ] && others "Windows machines" "$windows_pid"; then windows=1; fi
fi
install -d "$HOME/.local/bin"
if [ -z "$darwin" ]; then install -d "$HOME/.config/systemd/user"; fi
# A backup before anything changes (scripts/backup.py: our own instance's backup, not shipped; it
# opens the database read-only, and the old server keeps running until the restart below).
if [ -n "${AGENTFLOW_CONFIG:-}" ] || [ -f "$HOME/.config/agentflow/config.toml" ]; then
  python3 scripts/backup.py --no-export --name "pre-install-$(scripts/version.sh 2>/dev/null | tr -c 'A-Za-z0-9.\n-' '-' | tail -c 40)" ||
    { echo "the backup failed; nothing was installed" >&2; exit 1; }
fi
# Copy next to the old binary, then rename: a running server keeps its file until it restarts.
for bin in agentflow flow agentflow-builder; do
  install -m 755 "$rel/$bin" "$HOME/.local/bin/.$bin.new"
  mv "$HOME/.local/bin/.$bin.new" "$HOME/.local/bin/$bin"
done
# flow-run was the same program by another name; `flow run` replaces it.
if [ -L "$HOME/.local/bin/flow-run" ]; then rm "$HOME/.local/bin/flow-run"; fi
# Checked (a program for a Mac, of this version) and put in the server's data folder, before it
# starts: it then hands out these and no older ones.
if [ -n "$mac" ]; then
  "$HOME/.local/bin/agentflow" clients add macos-aarch64 "target/$M/release/flow" "target/$M/release/agentflow-builder" ||
    echo "warning: the server doesn't take the Mac programs; Macs get no flow of this version" >&2
fi
if [ -n "$windows" ]; then
  "$HOME/.local/bin/agentflow" clients add windows-x86_64 "target/$W/release/flow.exe" "target/$W/release/agentflow-builder.exe" ||
    echo "warning: the server doesn't take the Windows programs; Windows gets no flow of this version" >&2
fi
if [ -n "$darwin" ]; then
  # Written for the program just installed, and (re)started with it.
  "$HOME/.local/bin/agentflow" launch-agent
  exit 0
fi
install -m 644 packaging/agentflow.service "$HOME/.config/systemd/user/agentflow.service"
# The daily backup, which the server no longer makes itself (D-315).
install -m 755 scripts/backup.py "$HOME/.local/bin/agentflow-backup"
install -m 644 scripts/agentflow-backup.service scripts/agentflow-backup.timer "$HOME/.config/systemd/user/"
systemctl --user daemon-reload
systemctl --user enable agentflow.service >/dev/null
systemctl --user enable --now agentflow-backup.timer >/dev/null
systemctl --user restart agentflow.service
sleep 1
systemctl --user --no-pager --lines=5 status agentflow.service
