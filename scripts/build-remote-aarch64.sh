#!/usr/bin/env bash
# Build the production aarch64 binary on pve-compute instead of on the box that
# serves the agent.
#
# WHY THIS EXISTS
#     The OCI host runs the daemon *and* the Hermes gateway, and every process in
#     that user session shares one cgroup capped at MemoryHigh=6G. The final LTO
#     link of the `zeroclaw` binary peaks near 6 GB on its own, so a local
#     release build pushes the cgroup over its limit and the kernel throttles
#     every allocation: one observed run logged 952,664 `memory.events high`
#     entries and spent 76 minutes wall clock to accumulate 8 minutes of CPU,
#     with the system otherwise 90%+ idle. It is not slow because compiling is
#     slow. It is slow because the kernel is deliberately pausing it, while the
#     same throttling squeezes the live agent sharing that cgroup.
#
#     pve-compute has 28 cores and 80 GB and no such cap.
#
# THE GLIBC TRAP
#     pve-compute runs Debian 13 (glibc 2.41); the OCI host runs Ubuntu 24.04
#     (glibc 2.39). A plain cross-build links against the *builder's* glibc, so
#     the binary loads fine on the builder and dies on the target with
#     `version 'GLIBC_2.41' not found`. `cargo-zigbuild` accepts the glibc
#     version inside the target triple and pins it, which is the whole reason
#     zig is installed there rather than gcc-aarch64-linux-gnu.
#
#     The check at the end is not decoration: it reads the highest GLIBC_* symbol
#     the artifact actually requires and refuses to hand over a binary that the
#     production host cannot load. A build that "succeeded" and then fails at
#     exec is worse than one that never finished.
set -euo pipefail

readonly HOST="${ZC_BUILD_HOST:-pve-compute}"
readonly REMOTE_SRC="${ZC_REMOTE_SRC:-/root/zc-src}"
readonly TARGET_GLIBC="${ZC_TARGET_GLIBC:-2.39}"
readonly TRIPLE="aarch64-unknown-linux-gnu"
readonly FEATURES="${ZC_FEATURES:-whatsapp-web}"
readonly LOCAL_OUT="${1:-target/release/zeroclaw-remote}"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

command -v rsync >/dev/null || die "rsync is required"
ssh -o ConnectTimeout=10 -o BatchMode=yes "$HOST" true 2>/dev/null \
  || die "cannot reach $HOST over ssh"

# The source of truth for what gets built is this working tree, so ship it
# rather than trusting whatever the remote happens to have checked out. Excludes
# keep the transfer to source: target/ alone is tens of gigabytes.
log "syncing working tree to $HOST:$REMOTE_SRC"
rsync -az --delete \
  --exclude 'target/' --exclude '.git/' --exclude 'node_modules/' \
  --exclude '*.log' --exclude 'web/dist/' \
  ./ "$HOST:$REMOTE_SRC/"

log "building $TRIPLE (glibc pinned to $TARGET_GLIBC) on $HOST's 28 cores"

# The build runs as a TRANSIENT SYSTEMD UNIT on the build host, not as a child
# of this ssh connection.
#
# Why: `ssh host cargo build` ties a 10-minute compile to a network connection
# and to the caller's process tree. Killing the local ssh client does NOT kill
# the remote cargo — it orphans it, still holding the target-directory lock, so
# the next attempt blocks on "Blocking waiting for file lock" and looks like it
# is building when it is doing nothing. Worse, the reverse also bit: SIGTERM
# reaching this script killed a healthy 10-minute build outright (SCRIPT_EXIT
# 143). Both failure modes are the same root cause — the build's lifetime was
# tied to a session that has no business owning it.
#
# systemd-run --unit gives the work a NAME on the build host: it survives ssh
# drops, it can be polled, and re-running this script reattaches to the same
# unit instead of racing a ghost.
readonly UNIT="zc-build-$(id -u)"
# Stamped before launch so the staleness check below can tell "this run built
# it" from "a previous run left it there".
readonly BUILD_STARTED_AT="$(date +%s)"

ssh "$HOST" bash -euo pipefail <<REMOTE
# A previous unit that is still running owns the lock; a finished one just
# leaves state behind. Either way, clear it before starting a new build.
if systemctl is-active --quiet "$UNIT.service" 2>/dev/null; then
  echo "==> stopping previous $UNIT still running on \$(hostname)"
  systemctl stop "$UNIT.service" || true
  # Wait for the lock holder to actually exit, or the new build inherits the
  # exact "waiting for file lock" stall this indirection exists to prevent.
  for _ in \$(seq 1 30); do
    systemctl is-active --quiet "$UNIT.service" || break
    sleep 1
  done
fi
systemctl reset-failed "$UNIT.service" 2>/dev/null || true

# The repo pins rustc 1.96.1; a mismatch invalidates the build the same way it
# invalidates local validation. Checked BEFORE launching so the failure is
# immediate and visible rather than buried in a detached unit's journal.
export PATH="\$HOME/.cargo/bin:/usr/local/bin:\$PATH"
have="\$(rustc --version | awk '{print \$2}')"
[ "\$have" = "1.96.1" ] || { echo "rustc \$have != 1.96.1" >&2; exit 1; }

systemd-run --unit="$UNIT" --collect --quiet \\
  --working-directory="$REMOTE_SRC" \\
  --setenv=PATH="\$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin" \\
  --setenv=CARGO_INCREMENTAL=0 \\
  --setenv=HOME="\$HOME" \\
  --setenv=XDG_CACHE_HOME="\$HOME/.cache" \\
  --setenv=RUSTFLAGS="-L /usr/lib/gcc-cross/aarch64-linux-gnu/14 -l static=stdc++" \\
  cargo zigbuild --release --bin zeroclaw \\
    --features "$FEATURES" \\
    --target "$TRIPLE.$TARGET_GLIBC"
echo "==> launched $UNIT on \$(hostname) (detached; survives ssh)"
REMOTE

# ONNX Runtime (ort-sys, pulled in by memory-local-embeddings) ships a PREBUILT
# aarch64 C++ library built against GNU libstdc++. zig supplies LLVM's libc++
# instead, so every std:: symbol in that archive comes up undefined at link time
# (187 of them) even though the Rust half compiled clean.
#
# TWO parts are required, and the first alone silently changes nothing:
#   -L <dir>   adds a SEARCH PATH — it does not link anything.
#   -l stdc++  is what actually links the library.
# A first attempt passed only `-L` and failed with the identical 187 errors,
# which reads exactly like "the fix didn't work" rather than "the fix was never
# applied".
#
# The path is the gcc-cross directory, not /usr/aarch64-linux-gnu/lib: the
# latter ships only `libstdc++.so.6` (the runtime soname), while linking needs
# the `libstdc++.so` symlink, which lives with the cross compiler.
#
# Dynamic linking is correct here — production's binary already resolves
# libstdc++.so.6 from the system and quetzalogic provides it, so this matches
# what is known to run rather than inventing a static variant.
#
# Passed via --setenv because ssh does not forward arbitrary environment
# variables — exporting RUSTFLAGS in the CALLER's shell silently does nothing.

# Follow the detached unit to completion. The build owns its own lifetime now;
# this loop only watches, so interrupting it costs nothing but the view.
log "waiting for $UNIT (safe to interrupt — the build continues on $HOST)"
while ssh "$HOST" "systemctl is-active --quiet $UNIT.service"; do
  sleep 20
done

remote_rc="$(ssh "$HOST" "systemctl show $UNIT.service -p ExecMainStatus --value" 2>/dev/null || echo '?')"
ssh "$HOST" "journalctl -u $UNIT.service --no-pager -n 25" 2>/dev/null || true
[ "$remote_rc" = "0" ] || die "remote build failed (exit $remote_rc) — see journal above"

readonly REMOTE_BIN="$REMOTE_SRC/target/$TRIPLE/release/zeroclaw"

# Refuse to ship an artifact the build we just ran did not produce.
#
# A detached unit that dies in its first second (a bad env var, a missing tool)
# leaves the PREVIOUS build's binary sitting at exactly this path. Everything
# downstream — fetch, glibc check, feature gate — then runs happily against a
# stale file and reports on the wrong artifact. That happened here: the unit
# failed instantly with `zig cc: AppDataDirUnavailable` (systemd-run starts with
# a minimal environment, so zig had no HOME to resolve its cache from) and the
# feature gate dutifully reported three missing features in a binary that was
# never rebuilt.
#
# The mtime must be newer than the moment this run started.
remote_mtime="$(ssh "$HOST" "stat -c %Y '$REMOTE_BIN' 2>/dev/null || echo 0")"
if [ "$remote_mtime" -lt "$BUILD_STARTED_AT" ]; then
  die "remote binary is older than this build (mtime $remote_mtime < start $BUILD_STARTED_AT) — the build produced nothing; the file on disk is a leftover"
fi

# Verify on the builder, before transfer: if the artifact needs a newer glibc
# than production has, stop here instead of shipping a binary that cannot exec.
log "checking glibc requirements against target ($TARGET_GLIBC)"
highest="$(ssh "$HOST" "objdump -T '$REMOTE_BIN' | grep -oE 'GLIBC_2\.[0-9]+' | sort -uV | tail -1")"
[ -n "$highest" ] || die "could not read glibc symbols from $REMOTE_BIN"
need="${highest#GLIBC_}"
if [ "$(printf '%s\n%s\n' "$need" "$TARGET_GLIBC" | sort -V | tail -1)" != "$TARGET_GLIBC" ]; then
  die "binary requires glibc $need but production has $TARGET_GLIBC — it would fail to exec"
fi
log "highest required: $highest (ok)"

mkdir -p "$(dirname "$LOCAL_OUT")"
log "fetching binary"
rsync -z --progress "$HOST:$REMOTE_BIN" "$LOCAL_OUT"
chmod +x "$LOCAL_OUT"

file "$LOCAL_OUT" | grep -q 'ARM aarch64' || die "fetched artifact is not aarch64"

# Prove every requested feature is actually COMPILED IN, not merely requested.
#
# This is not paranoia: a binary built without `memory-local-embeddings` starts
# cleanly, connects, answers — and silently has no embedder. That exact
# regression shipped on 2026-08-02 (a build missing `--features`) and went
# unnoticed for two days of dead semantic recall. A channel feature fails the
# same way: the agent comes up mute rather than crashing. Compiling is not the
# contract; the symbols are.
log "verifying features survived into the artifact"
declare -A FEATURE_SYMBOL=(
  [memory-local-embeddings]='jina|fastembed|ort'
  [whatsapp-web]='whatsapp'
  [channel-telegram]='telegram'
  [channel-discord]='discord'
  [channel-slack]='slack'
  [channel-matrix]='matrix'
  [channel-signal]='signal'
  [channel-irc]='irc'
  [channel-email]='smtp|imap'
)
missing=0
IFS=',' read -ra _requested <<<"$FEATURES"
for feat in "${_requested[@]}"; do
  feat="$(printf '%s' "$feat" | tr -d '[:space:]')"
  pattern="${FEATURE_SYMBOL[$feat]:-}"
  [ -n "$pattern" ] || continue   # no symbol contract for this feature
  # `grep -q` exits the moment it matches, which sends SIGPIPE to `strings`
  # still writing into the pipe. Under `set -o pipefail` that dead writer makes
  # the whole pipeline exit 141, so a SUCCESSFUL match is reported as a missing
  # feature — the gate failed loudest on exactly the binaries that were correct.
  #
  # Reading the stream to completion removes the race: no early exit, no
  # SIGPIPE, and the exit code reflects the match instead of the plumbing.
  if strings "$LOCAL_OUT" | grep -ciE "$pattern" >/dev/null; then
    log "  $feat: present"
  else
    printf '\033[1;31merror:\033[0m %s\n' \
      "  $feat: NO symbols matching /$pattern/ — built without it" >&2
    missing=1
  fi
done
[ "$missing" -eq 0 ] || die "artifact is missing requested features — do NOT deploy"

log "built $(du -h "$LOCAL_OUT" | cut -f1)  md5=$(md5sum "$LOCAL_OUT" | cut -c1-12)"
log "install with: sudo install -m755 $LOCAL_OUT /usr/local/lib/zeroclaw/zeroclaw-bin"
