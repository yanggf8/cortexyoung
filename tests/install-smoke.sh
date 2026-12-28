#!/usr/bin/env bash
set -euo pipefail
# Offline smoke test for install.sh — mocked download/cargo, temp HOME
# Covers: first-install, identical rerun, managed update, unmanaged-collision
#         refusal, unsupported OS/arch, wrong version detection, profile
#         idempotency, uninstall, SHA fail-closed, cargo-install fallback,
#         manifest v2 migration,
#         sg≠ast-grep, two-skill rollback, uninstall v2, DB interrupt recovery.
# No network is used. Run: bash tests/install-smoke.sh

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
INSTALL_SH="$REPO_ROOT/install.sh"
MANAGED_SIGNATURE="managed by cortexyoung install.sh"
STAMP_NAME=".cortexyoung-managed"
PASS=0; FAIL=0

pass() { PASS=$((PASS+1)); echo "  PASS: $*"; }
fail() { FAIL=$((FAIL+1)); echo "  FAIL: $*"; }

assert_file_exists() {
  if [ -f "$1" ]; then pass "$2"; else fail "$2 (missing: $1)"; fi
}
assert_file_not_exists() {
  if [ ! -f "$1" ]; then pass "$2"; else fail "$2 (should not exist: $1)"; fi
}
assert_contains() {
  if grep -qF "$2" "$1" 2>/dev/null; then pass "$3"; else fail "$3 (not found: $2 in $1)"; fi
}
assert_not_contains() {
  if ! grep -qF "$2" "$1" 2>/dev/null; then pass "$3"; else fail "$3 (should not contain: $2 in $1)"; fi
}
# A SKILL.md the loader cannot parse is worse than a missing file: it is on disk, green in every
# "is it there" assertion, and silently skipped by both agents. These two pin the shape.
assert_frontmatter_first() {
  if [ "$(head -n 1 "$1" 2>/dev/null)" = "---" ]; then pass "$2"; else fail "$2 (line 1 is not '---' in $1)"; fi
}
# assert_frontmatter_keys_only: everything between the two `---` lines must be a YAML key. A
# comment there is legal YAML and no loader rejects it, which is exactly why the old assertions
# kept passing: the documented shape is keys only, and installer bookkeeping is not a key.
assert_frontmatter_keys_only() {
  local fence
  fence="$(awk 'NR==1{next} $0=="---"{exit} {print}' "$1" 2>/dev/null)"
  if [ -z "$fence" ]; then
    fail "$2 (no frontmatter block in $1)"
  elif grep -qE '^[[:space:]]*(#|$)' <<< "$fence"; then
    fail "$2 (frontmatter holds a comment or blank line: $1)"
  else
    pass "$2"
  fi
}
# The gate has to be able to fail, so the negative form is asserted on the fixtures too.
assert_frontmatter_keys_only_rejects() {
  local fence
  fence="$(awk 'NR==1{next} $0=="---"{exit} {print}' "$1" 2>/dev/null)"
  if grep -qE '^[[:space:]]*(#|$)' <<< "$fence"; then pass "$2"
  else fail "$2 (the key-only gate accepted a comment inside the fence)"; fi
}
# assert_pristine_skill: what landed in the agent home is the repo file, byte for byte.
assert_pristine_skill() {
  if cmp -s "$1" "$2" && ! grep -qF "$MANAGED_SIGNATURE" "$1"; then pass "$3"
  else fail "$3 (deployed bytes differ from $2)"; fi
}
# assert_skill_claimed: the stamp beside the skill must claim exactly these bytes. Ownership that
# does not track content would let the installer overwrite a file the user has since edited.
assert_skill_claimed() {
  local stamp hash
  stamp="$(dirname "$1")/$STAMP_NAME"
  hash="$(sha256sum "$1" 2>/dev/null | awk '{print $1}')"
  if [ -f "$stamp" ] && [ -n "$hash" ] && grep -qF "skill_sha256:$hash" "$stamp"; then pass "$2"
  else fail "$2 (no stamp claiming $1 at $stamp)"; fi
}
# `stat -c` is GNU; BSD and macOS use `stat -f`, and this installer supports Darwin
# (`install.sh:140-166`). Define the probe once, near the other assert helpers.
inode_of() { stat -c %i "$1" 2>/dev/null || stat -f %i "$1"; }

# ── isolated HOME ────────────────────────────────────────────────
# Every temp file and HOME this run makes lives under one root, removed on exit: each run used to
# leave about 44 MB in /tmp, and 2026-10-27 found 424 of them (about 11 GB) on one machine.
SMOKE_ROOT="$(mktemp -d)"
export TMPDIR="$SMOKE_ROOT"
trap 'rm -rf "$SMOKE_ROOT"' EXIT
TMPHOME="$(mktemp -d)"
export HOME="$TMPHOME"
export XDG_DATA_HOME="$HOME/.local/share"
mkdir -p "$HOME/.claude/skills" "$HOME/.local/share" "$HOME/.cargo/bin"

ORIGINAL_PATH="$PATH"
# Mock xg binary. Nothing installs or checks xg any more (retired 2026-09-10), but the uninstall
# tests below still assert that a machine's own `xg` is never removed -- an unowned binary this
# installer merely knows the name of. That assertion needs a real file to point at.
cat > "$HOME/.cargo/bin/xg" <<'MOCKXG'
#!/usr/bin/env bash
echo "xg 0.7.0"
MOCKXG
chmod +x "$HOME/.cargo/bin/xg"
export PATH="$HOME/.cargo/bin:$PATH"

# ── offline fakes: ast-grep (pinned), npm, cargo ─────────────────
mkdir -p "$TMPHOME/fakebin"
cat > "$TMPHOME/fakebin/ast-grep" <<'FAKEAG'
#!/usr/bin/env bash
if [ "$1" = "--version" ]; then echo "ast-grep 0.45.3"; else echo "ast-grep 0.45.3"; fi
FAKEAG
chmod +x "$TMPHOME/fakebin/ast-grep"
cat > "$TMPHOME/fakebin/npm" <<'FAKENPM'
#!/usr/bin/env bash
exit 0
FAKENPM
chmod +x "$TMPHOME/fakebin/npm"
cat > "$TMPHOME/fakebin/cargo" <<'FAKECARGO'
#!/usr/bin/env bash
echo "cargo 1.88.0"
if [ -n "${FAKE_CARGO_LOG:-}" ] && [ "$1" = "build" ]; then
  printf 'cargo %s\n' "$*" >> "$FAKE_CARGO_LOG"
fi
exit 0
FAKECARGO
chmod +x "$TMPHOME/fakebin/cargo"
cat > "$TMPHOME/fakebin/curl" <<'FAKECURL_STUB'
#!/usr/bin/env bash
exit 1
FAKECURL_STUB
chmod +x "$TMPHOME/fakebin/curl"
cat > "$TMPHOME/fakebin/wget" <<'FAKEWGET_STUB'
#!/usr/bin/env bash
exit 1
FAKEWGET_STUB
chmod +x "$TMPHOME/fakebin/wget"
export PATH="$TMPHOME/fakebin:$PATH"

# Mock curl/wget to avoid network: intercept install.sh download path by
# pre-creating a fake asset? Instead we test the skill/profile/manifest
# paths directly — binary install is skipped because mock xg already matches
# and mock ast-grep already matches.

# Never the real crontab: the cron step of every install below reads and writes this file.
CORT_CRONTAB_FILE="$(mktemp)"
export CORT_CRONTAB_FILE

echo "=== install-smoke: temp HOME=$TMPHOME ==="

# ── 1. first install (cort skill only) ────────────────────────────
echo "--- Test 1: first install ---"
bash "$INSTALL_SH" > /tmp/smoke1.log 2>&1; cat /tmp/smoke1.log | sed 's/^/    /'
assert_file_exists "$HOME/.claude/skills/cort/SKILL.md" "cort skill installed"
assert_file_not_exists "$HOME/.claude/skills/ast-grep/SKILL.md" "old ast-grep skill not installed"
assert_not_contains "$HOME/.claude/skills/cort/SKILL.md" "$MANAGED_SIGNATURE" "deployed SKILL.md holds no installer bookkeeping"
assert_frontmatter_first "$HOME/.claude/skills/cort/SKILL.md" "deployed skill keeps its YAML fence on line 1"
assert_frontmatter_keys_only "$HOME/.claude/skills/cort/SKILL.md" "deployed frontmatter holds only YAML keys"
assert_pristine_skill "$HOME/.claude/skills/cort/SKILL.md" "$REPO_ROOT/skills/cort/SKILL.md" "deployed skill is the repo source byte for byte"
assert_skill_claimed "$HOME/.claude/skills/cort/SKILL.md" "ownership recorded in the stamp file beside the skill"
assert_file_exists "$HOME/.codex/skills/cort/SKILL.md" "Codex cort skill installed"
assert_file_not_exists "$HOME/.codex/skills/ast-grep/SKILL.md" "old Codex ast-grep skill not installed"

# Legacy migration uses the stamp's hash, independent of the new skill's bytes.
OLD_SKILL="$HOME/.claude/skills/ast-grep/SKILL.md"
mkdir -p "$(dirname "$OLD_SKILL")"
printf '%s\n' '---' 'name: ast-grep' 'description: old' '---' 'old body' > "$OLD_SKILL"
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  ensure_skill_stamp "$OLD_SKILL" )
bash "$INSTALL_SH" --force > /tmp/smoke-legacy-owned.log 2>&1
assert_file_not_exists "$OLD_SKILL" "owned, unchanged old skill removed on reinstall"
assert_contains /tmp/smoke-legacy-owned.log "removed old ast-grep skill:" "owned legacy removal is reported"
mkdir -p "$(dirname "$OLD_SKILL")"
printf '%s\n' '---' 'name: ast-grep' 'description: old' '---' 'old body' > "$OLD_SKILL"
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  ensure_skill_stamp "$OLD_SKILL" )
printf 'user edit\n' >> "$OLD_SKILL"
bash "$INSTALL_SH" --force > /tmp/smoke-legacy-edited.log 2>&1
assert_contains "$OLD_SKILL" "user edit" "modified old skill survives reinstall"
assert_contains /tmp/smoke-legacy-edited.log "old ast-grep skill kept (unowned or modified):" "modified legacy copy gets one notice"
rm -rf "$(dirname "$OLD_SKILL")"
assert_file_not_exists "$HOME/.claude/skills/xgrep/SKILL.md" "retired xgrep skill is never deployed"
# The hook is deployed in the same run as the skill: a routing half that has to be wired by hand
# is a routing half that stays unwired, which is what the 2026-09-01 mining window measured (745
# grep/rg triggers recorded by the harness, zero rows in usage.db, because nothing was wired).
assert_file_exists "$HOME/.claude/settings.json" "settings.json written by the hook deploy"
# The already-present ast-grep is the MACHINE's binary, not an installer asset: ast_grep_bin is
# the owned-asset ledger uninstall rm's exactly the path of, so claiming a pre-provisioned
# ast-grep here would make a later uninstall delete someone else's binary (found the hard way
# while deploying — the recorded fake was eaten by a later uninstall's cleanup). Unclaimed is
# the contract; the upgrader resolves the machine's ast-grep the way the product does.
assert_not_contains "$HOME/.local/share/cortexyoung/manifest" "ast_grep_bin:" "already-present ast-grep is never claimed as an installer asset"
assert_contains "$HOME/.claude/settings.json" "hook-suggest" "PreToolUse hook wired in the same run as the skill"
assert_contains "$HOME/.claude/settings.json" '"matcher": "Bash"' "the hook is matched to Bash, not to every tool"
assert_contains "$HOME/.local/share/cortexyoung/manifest" "hook_settings:" "hook_settings recorded in the manifest"
assert_file_exists "$HOME/.local/share/cortexyoung/manifest" "manifest created"
assert_contains "$HOME/.local/share/cortexyoung/manifest" "manifest_version:2" "manifest version 2 recorded"
assert_contains "$HOME/.local/share/cortexyoung/manifest" "skill_cort:" "skill_cort recorded"
assert_contains "$HOME/.local/share/cortexyoung/manifest" "cort_bin:" "cort_bin recorded"
# The manifest is the only record uninstall has of what exists, and record_manifest is called about
# nine times per run. Truncating the live file and appending afterwards means an interruption
# between the two loses the key. A file replaced by rename gets a new inode; a file truncated in
# place keeps its inode, so this is the mechanism itself rather than a proxy for it.
MANIFEST="$HOME/.local/share/cortexyoung/manifest"
before_ino="$(inode_of "$MANIFEST")"
# `set --` clears the caller's positional parameters: install.sh's argument parser runs on source
# and would `exit 2` on any argument the smoke script itself was given. The MANIFEST_* assignments
# come AFTER the source, because sourcing re-runs the constants block (install.sh:21-22) and would
# overwrite them. All three are `export`ed, not merely assigned: shellcheck cannot see the reader
# (record_manifest lives in install.sh), and SC2034 reads an assigned-but-locally-unread variable
# as dead even when it is the whole point of the subshell.
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  export MANIFEST_FILE="$MANIFEST"
  MANIFEST_DIR="$(dirname "$MANIFEST")"
  export MANIFEST_DIR
  record_manifest "smoke_probe" "value" )
after_ino="$(inode_of "$MANIFEST")"
if [ "$before_ino" != "$after_ino" ]; then
  pass "record_manifest replaces the manifest rather than truncating it"
else
  fail "record_manifest truncated the live manifest (inode unchanged: $before_ino)"
fi
assert_contains "$MANIFEST" "smoke_probe:value" "the probe key was recorded"
for k in cort_bin hook_settings manifest_version; do
  assert_contains "$MANIFEST" "$k:" "record_manifest kept $k while adding another"
done
# A skill and its stamp are one unit: the stamp records the hash of the bytes beside it, and a
# mismatch is read as somebody else's file. Truncating the skill in place therefore does not merely
# corrupt it -- it revokes our own claim to it, and the next run refuses to repair what it no longer
# recognises as ours. Both must be replaced, so both inodes are checked.
SK_DIR="$(mktemp -d)"
printf 'seed\n' > "$SK_DIR/SKILL.md"
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  write_skill "$REPO_ROOT/skills/cort/SKILL.md" "$SK_DIR/SKILL.md" )
sk_ino="$(inode_of "$SK_DIR/SKILL.md")"
st_ino="$(inode_of "$SK_DIR/$STAMP_NAME")"
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  write_skill "$REPO_ROOT/skills/cort/SKILL.md" "$SK_DIR/SKILL.md" )
if [ "$sk_ino" != "$(inode_of "$SK_DIR/SKILL.md")" ]; then
  pass "the skill is published by replacement, not truncated in place"
else
  fail "the skill was truncated in place (inode unchanged: $sk_ino)"
fi
if [ "$st_ino" != "$(inode_of "$SK_DIR/$STAMP_NAME")" ]; then
  pass "the stamp is published by replacement too"
else
  fail "the stamp was truncated in place (inode unchanged: $st_ino)"
fi
assert_contains "$SK_DIR/$STAMP_NAME" "skill_sha256:" "the stamp still names the hash"
rm -rf "$SK_DIR"
# rename(2) cannot replace a non-empty directory, so swapping CORT_HOME in place is two renames
# with a gap where $CORT_HOME/pack does not exist. A hook firing in that gap reads a missing or
# half-copied pack, and a hash over a shortened file list looks perfectly legitimate. Renaming a
# symlink over a symlink is atomic; that is the whole mechanism.
CORT_HOME_PATH="$HOME/.local/share/cortexyoung/cort"
if [ -L "$CORT_HOME_PATH" ]; then
  pass "CORT_HOME is a symlink to a generation"
else
  fail "CORT_HOME is a directory, so activation cannot be one rename"
fi
# `readlink` exits 1 on a plain directory, which is fatal under the harness's `set -e` -- so on the
# RED run this line would abort the suite instead of letting the assertion above be reported.
gen1="$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")"
assert_file_exists "$CORT_HOME_PATH/cort" "the active generation carries the binary"
assert_file_exists "$CORT_HOME_PATH/pack/sgconfig.yml" "the active generation carries the pack"

# A second install must leave a usable installation. `|| true` here would let "the install failed
# before touching anything" pass every assertion below, because the first installation is still
# valid -- so its status is asserted rather than discarded. --force: a bare rerun hands off
# to cort_upgrade since Task 0 (see the hand-off block below); explicit insistence still reinstalls, and the
# byte-identical tree must land on the same generation id.
if bash "$INSTALL_SH" --force >/tmp/smoke_reinstall.log 2>&1; then
  pass "a forced reinstall succeeds"
else
  fail "the reinstall failed"; sed 's/^/    /' /tmp/smoke_reinstall.log | tail -5
fi
gen2="$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")"
if [ "$gen1" != "NOT-A-LINK" ] && [ "$gen2" != "NOT-A-LINK" ]; then
  pass "both generations are named"
else
  fail "a generation link was missing (gen1=$gen1 gen2=$gen2)"
fi
assert_file_exists "$CORT_HOME_PATH/cort" "the binary survived the reinstall"
assert_file_exists "$CORT_HOME_PATH/pack/sgconfig.yml" "the pack survived the reinstall"
# The reinstall is byte-identical, so it lands on the same generation id. That is the case an
# earlier draft got wrong: it did `rm -rf "$gen_dir"` while the live link still pointed there, so a
# failure between the removal and the move left the shim pointing at nothing.
if [ "$gen1" = "$gen2" ]; then
  pass "an identical rebuild reuses its generation rather than deleting and recreating it"
else
  fail "an identical rebuild changed generation (gen1=$gen1 gen2=$gen2)"
fi
# `fake_ast_grep` is a test double that cargo builds alongside cort; shipping it would be a
# second executable in the payload that nobody owns. `cort-upgrade` is repo-local for the same
# reason. Both are asserted DIRECTLY through the generation symlink (`test -e` follows it):
# `find <symlink> -name ...` does NOT descend (measured: empty result on a populated tree), so
# the old shape passed whether or not the file was there — a guard that cannot fail is not a
# guard.
if [ -e "$HOME/.local/share/cortexyoung/cort/fake_ast_grep" ]; then
  fail "dev-only fixture stays out of the installed payload"
else
  pass "dev-only fixture stays out of the installed payload"
fi
if [ -e "$HOME/.local/share/cortexyoung/cort/fake_gate" ]; then
  fail "fake_gate stays out of the installed payload"
else
  pass "fake_gate stays out of the installed payload"
fi
if [ -e "$HOME/.local/share/cortexyoung/cort/fake_aib" ]; then
  fail "fake_aib stays out of the installed payload"
else
  pass "fake_aib stays out of the installed payload"
fi
if [ -e "$HOME/.local/share/cortexyoung/cort/fake_ilogpipe" ]; then
  fail "fake_ilogpipe stays out of the installed payload"
else
  pass "fake_ilogpipe stays out of the installed payload"
fi
test -x "$REPO_ROOT/rust/target/release/cort_upgrade" \
  || fail "release build must produce cort_upgrade (smoke Step 6 builds release first)"
if [ -e "$HOME/.local/share/cortexyoung/cort/cort_upgrade" ]; then
  fail "cort-upgrade stays out of the installed payload"
else
  pass "cort-upgrade stays out of the installed payload"
fi
# ── Task 0: stage-only / activate-only / deferral ────────────────
echo "--- Task 0: stage-only builds without touching anything live ---"
MANIFEST_D="$HOME/.local/share/cortexyoung"
LINK_BEFORE="$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")"
CORTBIN_BEFORE="$(grep '^cort_bin:' "$MANIFEST_D/manifest" 2>/dev/null || echo "NONE")"
GEN="$(bash "$INSTALL_SH" --stage-only 2>/tmp/smoke_stage.log)" || {
  fail "stage-only exits 0"; sed 's/^/    /' /tmp/smoke_stage.log | tail -5
}
GEN_OK=0
if grep -q '^cort-[0-9a-f]\{12\}$' <<< "$GEN"; then
  pass "stage-only prints a generation id ($GEN)"
  GEN_OK=1
else
  fail "stage-only prints a generation id (got: $GEN)"
fi
if [ "$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")" = "$LINK_BEFORE" ]; then
  pass "stage-only leaves the live symlink alone"
else
  fail "stage-only moved the live symlink"
fi
if [ "$(grep '^cort_bin:' "$MANIFEST_D/manifest" 2>/dev/null || echo "NONE")" = "$CORTBIN_BEFORE" ]; then
  pass "stage-only writes no manifest row"
else
  fail "stage-only touched the manifest"
fi
if [ "$GEN_OK" -eq 1 ] && [ -x "$MANIFEST_D/$GEN/cort" ]; then
  pass "staged generation carries the binary"
else
  fail "staged generation missing executable ($MANIFEST_D/$GEN/cort)"
fi
if [ "$GEN_OK" -eq 1 ] && [ -f "$MANIFEST_D/$GEN/pack/sgconfig.yml" ]; then
  pass "staged generation carries the pack"
else
  fail "staged generation missing pack ($MANIFEST_D/$GEN/pack)"
fi
echo "--- Task 0: stage-only takes no installer lock ---"
LOCKFILE="$MANIFEST_D/.install.lock"
# flock (util-linux) and timeout (coreutils) are Linux tools; macOS ships neither. The lock this
# test holds is the whole point, so without the holder the assertion would observe nothing and
# read it as a failure -- the same SKIP convention Test 22 established below.
if ! command -v flock >/dev/null 2>&1 || ! command -v timeout >/dev/null 2>&1; then
  echo "  SKIP: flock/timeout unavailable"
else
  flock -x "$LOCKFILE" sleep 30 &
  LOCKHOLDER=$!
  if timeout 120 bash "$INSTALL_SH" --stage-only >/dev/null 2>&1; then
    pass "stage-only completes while the installer lock is held"
  else
    fail "stage-only blocked on the installer lock (it must skip it)"
  fi
  kill "$LOCKHOLDER" 2>/dev/null || true
  wait "$LOCKHOLDER" 2>/dev/null || true
fi
echo "--- Task 0: activate-only flips a validated generation ---"
if bash "$INSTALL_SH" --activate-only --gen "$GEN" >/tmp/smoke_activate.log 2>&1; then
  pass "activate-only exits 0 on a staged generation"
else
  fail "activate-only failed"; sed 's/^/    /' /tmp/smoke_activate.log | tail -5
fi
if [ "$GEN_OK" -eq 1 ] && [ "$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")" = "$MANIFEST_D/$GEN" ]; then
  pass "activate-only flips the live symlink to the staged generation"
else
  fail "activate-only did not flip the link (now: $(readlink "$CORT_HOME_PATH" 2>/dev/null || echo NOT-A-LINK))"
fi
# `--version` is answered by the BINARY since 2026-09-10, so it now travels the same exec path as
# every other verb and this assertion finally means what it says. It did not before: the shim
# intercepted --version on line 2 and returned before the exec on line 3, so this check passed with
# the link flipped, unflipped, or dangling -- it could not fail for the reason it names.
#
# Proving traversal takes two answers, not one. The shim's answer must equal what the payload IN
# THE FLIPPED GENERATION says when asked directly; a shim still resolving to the old generation, or
# answering by itself, disagrees with that.
SHIM_BIN="$(grep '^cort_bin:' "$MANIFEST_D/manifest" 2>/dev/null | cut -d: -f2- || echo NONE)"
SHIM_SAYS="$("$SHIM_BIN" --version 2>/dev/null || true)"
PAYLOAD_SAYS="$("$MANIFEST_D/$GEN/cort" --version 2>/dev/null || true)"
if [ -x "$SHIM_BIN" ] && [ -n "$PAYLOAD_SAYS" ] && [ "$SHIM_SAYS" = "$PAYLOAD_SAYS" ]; then
  pass "the shim answers by executing the payload behind the flipped link"
else
  fail "shim did not reach the flipped generation (shim=[$SHIM_SAYS] payload=[$PAYLOAD_SAYS])"
fi
# And the shim must not be answering on its own behalf: no --version text anywhere in it.
if grep -q -- "--version" "$SHIM_BIN" 2>/dev/null; then
  fail "the shim intercepts --version again — --check can no longer see a stale payload"
else
  pass "the shim intercepts nothing"
fi
if bash "$INSTALL_SH" --activate-only --gen "cort-000000000000" 2>/tmp/smoke_bogus.log; then
  fail "activate-only accepted a bogus generation id"
else
  if grep -q "incomplete" /tmp/smoke_bogus.log; then
    pass "activate-only refuses a bogus generation id naming incompleteness"
  else
    fail "activate-only refused without naming incompleteness"
  fi
fi
if [ "$GEN_OK" -eq 1 ] && [ "$(readlink "$CORT_HOME_PATH" 2>/dev/null || echo "NOT-A-LINK")" = "$MANIFEST_D/$GEN" ]; then
  pass "a refused activation leaves the link alone"
else
  fail "a refused activation moved the link"
fi
echo "--- Task 0: bare install on an installed machine hands off to cort_upgrade ---"
set +e
bash "$INSTALL_SH" >/tmp/smoke_defer.log 2>/tmp/smoke_defer.err
set -e
if grep -qF "existing installation — upgrading with rust/target/release/cort_upgrade" /tmp/smoke_defer.err; then
  pass "bare install on an installed machine says it is upgrading, on stderr"
else
  fail "bare install printed no hand-off line on stderr"
fi
# Proof cort_upgrade ran, not just that install.sh announced it: its verdict table is on stdout.
if grep -q '^skill_cort: ' /tmp/smoke_defer.log && grep -q '^hooks: ' /tmp/smoke_defer.log; then
  pass "the hand-off ran cort_upgrade (its verdict lines are the output)"
else
  fail "no cort_upgrade verdict lines in the hand-off output"
fi
# stdout is cort_upgrade's alone: the build's progress line goes to stderr on this path.
if ! grep -q 'building cort' /tmp/smoke_defer.log && grep -q '^[a-z_]*: ' < <(head -n 1 /tmp/smoke_defer.log); then
  pass "hand-off stdout starts with cort_upgrade's own output (no build line)"
else
  fail "hand-off stdout is not purely cort_upgrade's (first line: $(head -n 1 /tmp/smoke_defer.log))"
fi
if ! grep -q 'run this tree' /tmp/smoke_defer.err; then
  pass "the old decline message is gone"
else
  fail "the old decline message is still printed"
fi
if [ "$(grep -c '^cort_bin:' "$MANIFEST_D/manifest")" = "1" ]; then
  pass "a hand-off leaves exactly one cort_bin manifest entry"
else
  fail "a hand-off left a duplicated or missing cort_bin entry"
fi
# Flags cort_upgrade has no counterpart for are refused on the hand-off path, not silently dropped.
echo "--- Task 0: --no-hook and --gen are refused when upgrading ---"
REJ_SHA_BEFORE="$(sha256sum "$MANIFEST_D/manifest" | cut -d' ' -f1)"
for rejflag in "--no-hook" "--gen cort-000000000000" "--gen="; do
  set +e
  # shellcheck disable=SC2086
  bash "$INSTALL_SH" $rejflag >/tmp/smoke_rej.log 2>&1
  REJ_EC=$?
  set -e
  if [ "$REJ_EC" -eq 2 ] && grep -q 'does not apply when upgrading an existing installation' /tmp/smoke_rej.log; then
    pass "'$rejflag' on an installed machine exits 2 with an explanation"
  else
    fail "'$rejflag' on an installed machine exited $REJ_EC"
  fi
done
if [ "$(sha256sum "$MANIFEST_D/manifest" | cut -d' ' -f1)" = "$REJ_SHA_BEFORE" ]; then
  pass "a refused flag leaves the manifest byte-identical"
else
  fail "a refused flag changed the manifest"
fi
# --keep-mine is forwarded: an edited managed skill is kept and reported, not redeployed over.
echo "--- Task 0: --keep-mine reaches cort_upgrade on the hand-off ---"
KM_SKILL="$HOME/.claude/skills/cort/SKILL.md"
printf 'kept by --keep-mine\n' >> "$KM_SKILL"
set +e; bash "$INSTALL_SH" --keep-mine >/tmp/smoke_keep.log 2>/tmp/smoke_keep.err; set -e
assert_contains /tmp/smoke_keep.err "existing installation — upgrading with" "--keep-mine run still announces the hand-off"
assert_contains /tmp/smoke_keep.log "skill_cort: deferred-by-user" "--keep-mine reports the edited skill as deferred-by-user"
assert_contains "$KM_SKILL" "kept by --keep-mine" "--keep-mine left the edited skill alone"
set +e; bash "$INSTALL_SH" >/tmp/smoke_keep2.log 2>/dev/null; set -e
assert_not_contains "$KM_SKILL" "kept by --keep-mine" "without --keep-mine the upgrade redeploys the repo skill"
assert_pristine_skill "$KM_SKILL" "$REPO_ROOT/skills/cort/SKILL.md" "the redeployed skill is the repo file"
# Upgrade flags mean something only to cort_upgrade: on a fresh machine they are an error that
# names the flag and installs nothing.
echo "--- Task 0: upgrade flags are an error on a fresh install ---"
FLAGS_SAVED_HOME="$HOME"; FLAGS_SAVED_XDG="$XDG_DATA_HOME"
HOME="$(mktemp -d)"; export HOME; export XDG_DATA_HOME="$HOME/.local/share"
mkdir -p "$HOME/.claude/skills" "$HOME/.local/share"
for flagset in "--keep-mine" "--defer" "--ack skill_cort" "--ack=skill_cort"; do
  set +e
  # shellcheck disable=SC2086
  bash "$INSTALL_SH" $flagset >/tmp/smoke_flag.log 2>&1
  FLAG_EC=$?
  set -e
  if [ "$FLAG_EC" -eq 2 ]; then pass "fresh install rejects '$flagset' with exit 2"; else fail "fresh install with '$flagset' exited $FLAG_EC, want 2"; fi
done
assert_contains /tmp/smoke_flag.log "only applies when upgrading an existing installation" "the rejection explains itself"
if [ ! -e "$XDG_DATA_HOME/cortexyoung/manifest" ] && [ ! -e "$HOME/.claude/skills/cort/SKILL.md" ]; then
  pass "a rejected flag installs nothing"
else
  fail "a rejected flag still installed something"
fi
set +e; bash "$INSTALL_SH" --ack >/tmp/smoke_flag.log 2>&1; FLAG_EC=$?; set -e
if [ "$FLAG_EC" -eq 2 ] && grep -q -- '--ack needs a value' /tmp/smoke_flag.log; then pass "--ack without a value exits 2"; else fail "--ack without a value exited $FLAG_EC"; fi
set +e; bash "$INSTALL_SH" --check --keep-mine >/tmp/smoke_flag.log 2>&1; FLAG_EC=$?; set -e
if [ "$FLAG_EC" -eq 2 ]; then pass "--check does not take --keep-mine (exit 2)"; else fail "--check --keep-mine exited $FLAG_EC, want 2"; fi
export HOME="$FLAGS_SAVED_HOME"; export XDG_DATA_HOME="$FLAGS_SAVED_XDG"
# profile block — installer picks one candidate; check any of them
PROFILE_HIT=0
for p in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile" "$HOME/.config/fish/config.fish"; do
  if grep -qF "# >>> cortexyoung xg >>>" "$p" 2>/dev/null; then PROFILE_HIT=1; break; fi
done
if [ "$PROFILE_HIT" -eq 1 ]; then pass "profile PATH block added"; else fail "profile PATH block added"; fi
MANIFEST_LINES="$(wc -l < "$HOME/.local/share/cortexyoung/manifest" 2>/dev/null || echo 0)"
echo "    manifest lines: $MANIFEST_LINES"

# ── 2. identical rerun (idempotent) ──────────────────────────────
echo "--- Test 2: identical rerun (idempotent) ---"
# Post-Task-0 isolation: bare install.sh on an installed machine hands off to cort_upgrade, so
# every test below that exercises fresh-install behavior gets its own HOME instead of
# inheriting Test 1's machine. The fakebin mocks live on PATH globally; only per-HOME
# dirs need recreating (mirrors the setup above). XDG_DATA_HOME must follow HOME.
fresh_home() {
  FRESH_HOME="$(mktemp -d)"
  export HOME="$FRESH_HOME"
  export XDG_DATA_HOME="$HOME/.local/share"
  mkdir -p "$HOME/.claude/skills" "$HOME/.local/share" "$HOME/.cargo/bin"
  # The "pre-existing xg" the uninstall tests assert on: the mock lives per-HOME, because a
  # shared one would make one test's uninstall eat another test's binary.
  cat > "$HOME/.cargo/bin/xg" <<'MOCKXG_FRESH'
#!/usr/bin/env bash
echo "xg 0.7.0"
MOCKXG_FRESH
  chmod +x "$HOME/.cargo/bin/xg"
}
fresh_home_with_install() {
  fresh_home
  bash "$INSTALL_SH" > /tmp/smoke_fresh.log 2>&1 || {
    fail "fresh-home setup install failed"; sed 's/^/    /' /tmp/smoke_fresh.log | tail -5
    return 1
  }
}
# Installed files WITHOUT installer memory: the bare-install hand-off keys off the cort_bin
# manifest entry, but preflight/collision/repair logic lives downstream of it and reads file
# state alone. Tests exercising that downstream logic on an installed-looking machine remove
# the manifest after installing. (Uninstall tests are the exception — do_uninstall reads the
# manifest to know what is managed — and keep it.)
fresh_home_with_files_but_no_manifest() {
  fresh_home_with_install
  rm -f "$HOME/.local/share/cortexyoung/manifest"
}
# Count marker occurrences before
MARKER_COUNT_BEFORE=0
for p in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
  if [ -f "$p" ]; then
    c="$(grep -cF "# >>> cortexyoung xg >>>" "$p" 2>/dev/null || true)"
    MARKER_COUNT_BEFORE=$((MARKER_COUNT_BEFORE + c))
  fi
done
MANIFEST_SHA_T2="$(sha256sum "$HOME/.local/share/cortexyoung/manifest" 2>/dev/null | cut -d' ' -f1 || echo NONE)"
set +e
bash "$INSTALL_SH" > /tmp/smoke2.log 2>&1
EC2=$?
set -e
if grep -qF "existing installation — upgrading with" /tmp/smoke2.log && grep -q '^skill_cort: ' /tmp/smoke2.log; then
  pass "rerun on an installed machine hands off to cort_upgrade"
else
  fail "rerun did not hand off to cort_upgrade (exit $EC2)"
fi
if [ "$(sha256sum "$HOME/.local/share/cortexyoung/manifest" 2>/dev/null | cut -d' ' -f1 || echo NONE)" = "$MANIFEST_SHA_T2" ]; then pass "a handed-off steady-state rerun rewrites no manifest row"; else fail "a handed-off rerun rewrote the manifest"; fi
# Installed machines take the hand-off, not do_install, so the rename has to be retired there too.
echo "--- Test 2a: the upgrade hand-off retires an owned old ast-grep skill ---"
HO_NEW="$HOME/.claude/skills/cort/SKILL.md"
rm -rf "$(dirname "$HO_NEW")"
HO_OLD="$HOME/.claude/skills/ast-grep/SKILL.md"
mkdir -p "$(dirname "$HO_OLD")"
printf '%s\n' '---' 'name: ast-grep' 'description: old' '---' 'old body' > "$HO_OLD"
( set --; export SOURCE_ONLY=1
  # shellcheck disable=SC1090
  . "$INSTALL_SH"
  ensure_skill_stamp "$HO_OLD" )
set +e; bash "$INSTALL_SH" > /tmp/smoke2-legacy.log 2>&1; set -e
assert_file_not_exists "$HO_OLD" "the hand-off removed the owned, unchanged old skill"
assert_contains /tmp/smoke2-legacy.log "removed old ast-grep skill:" "the hand-off reports the removal"
assert_pristine_skill "$HO_NEW" "$REPO_ROOT/skills/cort/SKILL.md" "the hand-off deployed cort byte-for-byte"
rm -rf "$(dirname "$HO_NEW")"
set +e; bash "$INSTALL_SH" > /tmp/smoke2-deleted.log 2>&1; set -e
assert_file_not_exists "$HO_NEW" "the hand-off does not resurrect a deliberately deleted cort skill"
MARKER_COUNT_AFTER=0
for p in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
  if [ -f "$p" ]; then
    c="$(grep -cF "# >>> cortexyoung xg >>>" "$p" 2>/dev/null || true)"
    MARKER_COUNT_AFTER=$((MARKER_COUNT_AFTER + c))
  fi
done
if [ "$MARKER_COUNT_BEFORE" -eq "$MARKER_COUNT_AFTER" ]; then pass "a handed-off rerun duplicates no profile block"; else fail "a handed-off rerun touched the profile ($MARKER_COUNT_BEFORE -> $MARKER_COUNT_AFTER)"; fi
if [ "$(grep -c '^cort_bin:' "$HOME/.local/share/cortexyoung/manifest")" = "1" ]; then pass "a handed-off rerun leaves one cort_bin row"; else fail "a handed-off rerun duplicated or lost the cort_bin row"; fi

# Exit-status and stdout pass-through, deterministically. A forwarded flag cannot make cort_upgrade
# fail (--ack either persists a valid name or exits 2), so the reproducible non-zero is a drift it cannot
# repair: a manifest key no release knows. It exits 1 (Partial) on every run, from any state.
echo "--- Test 2b: install.sh's exit status and stdout are cort_upgrade's ---"
fresh_home_with_install
printf 'smoke_unknown_key:1\n' >> "$HOME/.local/share/cortexyoung/manifest"
set +e
"$REPO_ROOT/rust/target/release/cort_upgrade" >/tmp/smoke_pt_direct0.log 2>/dev/null; PT_D0=$?
"$REPO_ROOT/rust/target/release/cort_upgrade" >/tmp/smoke_pt_direct.log 2>/dev/null; PT_D=$?
bash "$INSTALL_SH" >/tmp/smoke_pt_via.log 2>/dev/null; PT_V=$?
set -e
if [ "$PT_D" -ne 0 ] && [ "$PT_D" -eq "$PT_D0" ] && [ "$PT_V" -eq "$PT_D" ]; then
  pass "install.sh exits with cort_upgrade's non-zero status ($PT_V)"
else
  fail "exit pass-through broke (direct $PT_D0/$PT_D, via install.sh $PT_V)"
fi
if cmp -s /tmp/smoke_pt_direct.log /tmp/smoke_pt_via.log && grep -q '^manifest_keys: drifted' /tmp/smoke_pt_via.log; then
  pass "install.sh's stdout is byte-identical to cort_upgrade's"
else
  fail "stdout differs between direct cort_upgrade and install.sh hand-off"
fi

# --ack validates its names against this run's diagnosis: a typo is a fatal error (exit 2) that
# names the unknown ack and lists the valid components, and persists NOTHING (valid names on the
# same command line included).
echo "--- Test 2c: --ack rejects an unknown component name and persists nothing ---"
fresh_home_with_install
set +e
ACK_CACHE="$HOME/.cache/cortex-ng"
CORT_CACHE_DIR="$ACK_CACHE" "$REPO_ROOT/rust/target/release/cort_upgrade" --ack smoke_bogus --ack skill_cort >/tmp/smoke_ack_out.log 2>/tmp/smoke_ack_err.log; ACK_EC=$?
set -e
if [ "$ACK_EC" -eq 2 ] && grep -q 'smoke_bogus' /tmp/smoke_ack_err.log && grep -q 'valid component names' /tmp/smoke_ack_err.log; then
  pass "--ack with an unknown name exits 2 and names it"
else
  fail "--ack with an unknown name exited $ACK_EC"; sed 's/^/    /' /tmp/smoke_ack_err.log | tail -5
fi
# Pin the store path the binary uses (CORT_CACHE_DIR may be inherited from the caller).
if [ ! -e "$ACK_CACHE/.upgrade-acks" ] && [ -z "$(find "$HOME" -name .upgrade-acks 2>/dev/null)" ]; then
  pass "a rejected --ack persists nothing, valid names on the same line included"
else
  fail "a rejected --ack left an ack store behind"
fi
# Positive control: a valid name alone lands in exactly that store, so the absence above is proof.
set +e
CORT_CACHE_DIR="$ACK_CACHE" "$REPO_ROOT/rust/target/release/cort_upgrade" --check --ack skill_cort >/dev/null 2>&1
set -e
if grep -qx 'skill_cort' "$ACK_CACHE/.upgrade-acks" 2>/dev/null; then
  pass "a valid --ack persists to the store Test 2c checked"
else
  fail "a valid --ack did not persist to $ACK_CACHE/.upgrade-acks"
fi

# ── 3. managed update (installer replaces outdated managed skill) ─
echo "--- Test 3: a deployed skill edited in place is a collision, not a licence to overwrite ---"
fresh_home_with_files_but_no_manifest
printf 'the user tuned this line by hand\n' >> "$HOME/.claude/skills/cort/SKILL.md"
set +e
bash "$INSTALL_SH" > /tmp/smoke3.log 2>&1
EC3=$?
set -e
if [ "$EC3" -ne 0 ] && grep -q "unmanaged.*collision" /tmp/smoke3.log; then
  pass "an in-place edit of a deployed skill is refused"
else
  fail "an in-place edit of a deployed skill is refused (exit=$EC3)"
fi
assert_contains "$HOME/.claude/skills/cort/SKILL.md" "the user tuned this line by hand" "the hand edit survives the refusal"
# The stamp recorded the bytes we deployed, so any drift at all reads as someone else's file.
# --force is the documented way back, and it re-claims the new bytes.
bash "$INSTALL_SH" --force > /tmp/smoke3b.log 2>&1; cat /tmp/smoke3b.log | sed 's/^/    /' > /dev/null
assert_pristine_skill "$HOME/.claude/skills/cort/SKILL.md" "$REPO_ROOT/skills/cort/SKILL.md" "--force restores the repo source"
assert_skill_claimed "$HOME/.claude/skills/cort/SKILL.md" "--force re-claims the restored bytes"

# ── 4. unmanaged collision — should refuse without --force ───────
echo "--- Test 4: unmanaged collision refusal ---"
# Test 3's --force restore recreated installer memory; the refusal below needs preflight to
# run, so drop it again (files stay — same machine, continued story).
rm -f "$HOME/.local/share/cortexyoung/manifest"
cat > "$HOME/.claude/skills/cort/SKILL.md" <<'UNMANAGED'
---
name: ast-grep
description: user custom skill — unmanaged
---
custom content that differs from repo source
UNMANAGED
# Remove managed marker to simulate unmanaged
set +e
bash "$INSTALL_SH" > /tmp/smoke4.log 2>&1
EC=$?
set -e
if [ "$EC" -ne 0 ] && grep -q "unmanaged.*collision" /tmp/smoke4.log 2>/dev/null; then pass "unmanaged collision refused"; else fail "unmanaged collision refused (exit=$EC)"; cat /tmp/smoke4.log | sed 's/^/    /'; fi
# File must be untouched
assert_contains "$HOME/.claude/skills/cort/SKILL.md" "user custom skill" "unmanaged file untouched after refusal"

# ── 5. unmanaged collision with --force — backup and replace ─────
echo "--- Test 5: unmanaged collision with --force ---"
bash "$INSTALL_SH" --force > /tmp/smoke5.log 2>&1; cat /tmp/smoke5.log | sed 's/^/    /'
if ls "$HOME/.claude/skills/cort/SKILL.md.bak."* >/dev/null 2>&1; then pass "backup created on --force"; else fail "backup created on --force"; fi
assert_pristine_skill "$HOME/.claude/skills/cort/SKILL.md" "$REPO_ROOT/skills/cort/SKILL.md" "skill is the repo source after --force"
assert_skill_claimed "$HOME/.claude/skills/cort/SKILL.md" "--force deploy records the new bytes in the stamp"

# ── 6. unsupported OS/arch detection (inject via PATH shim) ───────
echo "--- Test 6: unsupported arch handling ---"
# No install here: the arch probe must fail before any manifest exists, and a bare install
# on an installed machine declines before probing. Fresh HOME, install IS the test.
fresh_home
# Test that install.sh fails on unknown arch by shimming uname
cat > "$TMPHOME/fakebin/uname" <<'FAKEUNAME'
#!/usr/bin/env bash
if [ "$1" = "-s" ]; then echo "Linux"; else echo "riscv64"; fi
FAKEUNAME
chmod +x "$TMPHOME/fakebin/uname"
set +e
PATH="$TMPHOME/fakebin:$PATH" bash "$INSTALL_SH" --check > /tmp/smoke6.log 2>&1 || true
# --check doesn't call detect_platform, so test via a fresh install with fake uname
# Remove managed skill to force preflight path that calls detect_platform
# Instead just verify the shim would trigger if install attempted
PATH="$TMPHOME/fakebin:$PATH" bash "$INSTALL_SH" > /tmp/smoke6b.log 2>&1; EC6=$?
set -e
if [ "$EC6" -ne 0 ] && grep -q "unsupported arch" /tmp/smoke6b.log 2>/dev/null; then pass "unsupported arch rejected"; else fail "unsupported arch rejected (exit=$EC6)"; cat /tmp/smoke6b.log | sed 's/^/    /'; fi
# Cleanup fake uname and restore PATH with fakebin preserved
rm -f "$TMPHOME/fakebin/uname"
export PATH="$TMPHOME/fakebin:$HOME/.cargo/bin:$ORIGINAL_PATH"

# ── 7. wrong version detection via --check ────────────────────────
echo "--- Test 7: wrong version detection ---"
# --check compares against an installation, so this needs an installed machine first (the
# 0.44.0 plant below would fail a fresh install at provisioning instead).
fresh_home_with_install
cat > "$TMPHOME/fakebin/ast-grep" <<'WRONGAG'
#!/usr/bin/env bash
echo "ast-grep 0.44.0"
WRONGAG
chmod +x "$TMPHOME/fakebin/ast-grep"
set +e
bash "$INSTALL_SH" --check > /tmp/smoke7.log 2>&1; EC7=$?
set -e
if [ "$EC7" -ne 0 ] && grep -q "MISMATCH" /tmp/smoke7.log 2>/dev/null; then pass "wrong version flagged by --check"; else fail "wrong version flagged by --check (exit=$EC7)"; cat /tmp/smoke7.log | sed 's/^/    /'; fi
# Restore correct mock
cat > "$TMPHOME/fakebin/ast-grep" <<'MOCKAG2'
#!/usr/bin/env bash
echo "ast-grep 0.45.3"
MOCKAG2
chmod +x "$TMPHOME/fakebin/ast-grep"
# Also keep xg correct
cat > "$HOME/.cargo/bin/xg" <<'MOCKXG2'
#!/usr/bin/env bash
echo "xg 0.7.0"
MOCKXG2
chmod +x "$HOME/.cargo/bin/xg"

# ── 8. uninstall (managed only) ───────────────────────────────────
echo "--- Test 8: uninstall ---"
fresh_home_with_install
# Ensure skill is managed before uninstall
bash "$INSTALL_SH" --force > /tmp/smoke8prep.log 2>&1; cat /tmp/smoke8prep.log | sed 's/^/    /' > /dev/null
bash "$INSTALL_SH" --uninstall > /tmp/smoke8.log 2>&1; cat /tmp/smoke8.log | sed 's/^/    /'
assert_file_not_exists "$HOME/.claude/skills/cort/SKILL.md" "skill removed on uninstall"
# Also check cort shim removed
if [ -f "$HOME/.local/bin/cort" ] || [ -f "$HOME/.cargo/bin/cort" ]; then fail "cort shim removed on uninstall (found in local/bin or cargo/bin)"; else pass "cort shim removed on uninstall"; fi
# PATH block removed
PROFILE_STILL=0
for p in "$HOME/.bashrc" "$HOME/.zshrc" "$HOME/.profile"; do
  if grep -qF "# >>> cortexyoung xg >>>" "$p" 2>/dev/null; then PROFILE_STILL=1; fi
done
if [ "$PROFILE_STILL" -eq 0 ]; then pass "profile block removed on uninstall"; else fail "profile block removed on uninstall"; fi
# xg binary: our mock was pre-existing (no legacy_xg_bin in manifest after skip), so must NOT be removed
assert_file_exists "$HOME/.cargo/bin/xg" "pre-existing xg binary preserved on uninstall"
# The hook goes out with everything else. Uninstall runs it before the binary is removed, because
# `cort hook-install --remove` is what owns the JSON edit.
if [ -f "$HOME/.claude/settings.json" ]; then
  assert_not_contains "$HOME/.claude/settings.json" "hook-suggest" "PreToolUse hook unwired on uninstall"
else
  pass "PreToolUse hook unwired on uninstall (settings.json absent)"
fi

# ── 9. SHA mismatch is fatal ─────────────────────────────────────
echo "--- Test 9: SHA mismatch is fatal ---"
# Fresh HOME, no install: reaching the download path IS the test, and a bare install on an
# installed machine would decline before downloading.
fresh_home
# Force download path by making ast-grep report wrong version
cat > "$TMPHOME/fakebin/ast-grep" <<'FAKEAG_WRONG'
#!/usr/bin/env bash
echo "ast-grep 0.44.0"
FAKEAG_WRONG
chmod +x "$TMPHOME/fakebin/ast-grep"
cat > "$TMPHOME/fakebin/curl" <<'FAKECURL'
#!/usr/bin/env bash
# Emit a payload that cannot match any recorded checksum.
for a in "$@"; do case "$a" in -o) next=out;; *) [ "${next:-}" = out ] && { printf 'corrupt' > "$a"; next=; };; esac; done
exit 0
FAKECURL
chmod +x "$TMPHOME/fakebin/curl"
set +e
PATH="$TMPHOME/fakebin:$PATH" bash "$INSTALL_SH" > /tmp/smoke9.log 2>&1
EC9=$?
set -e
if [ "$EC9" -ne 0 ] && grep -q "SHA-256 mismatch" /tmp/smoke9.log; then
  pass "SHA mismatch is fatal"
else
  fail "SHA mismatch is fatal (exit=$EC9)"; sed 's/^/    /' /tmp/smoke9.log
fi
assert_not_contains /tmp/smoke9.log "proceeding anyway" "no proceed-anyway path remains"
# Restore correct fakes
cat > "$TMPHOME/fakebin/ast-grep" <<'FAKEAG_RESTORED'
#!/usr/bin/env bash
echo "ast-grep 0.45.3"
FAKEAG_RESTORED
chmod +x "$TMPHOME/fakebin/ast-grep"
cat > "$TMPHOME/fakebin/curl" <<'FAKECURL_STUB2'
#!/usr/bin/env bash
exit 1
FAKECURL_STUB2
chmod +x "$TMPHOME/fakebin/curl"

# ── 9b. download failure falls back to cargo install at the provenance crate ──
echo "--- Test 9b: download failure falls back to cargo install ---"
# The default fakes never reach the fallback branch: curl/wget exit 1 (download fails) but the
# fake ast-grep already matches the pin, so install_ast_grep returns at "already present" and
# the crate name, version and --locked flag the fallback would use go unasserted. Force the
# branch the same way Test 9 forces the download branch: wrong version at the resolved path.
# The fake cargo then stands in for a successful install — overwriting the resolved ast-grep
# with the pinned version, which is what a real `cargo install` does to the binary.
fresh_home
cat > "$TMPHOME/fakebin/ast-grep" <<'FAKEAG_WRONG2'
#!/usr/bin/env bash
echo "ast-grep 0.44.0"
FAKEAG_WRONG2
chmod +x "$TMPHOME/fakebin/ast-grep"
export FAKE_CARGO_INSTALL_LOG="$TMPHOME/cargo-install.log"
cat > "$TMPHOME/fakebin/cargo" <<'FAKECARGO_INSTALL'
#!/usr/bin/env bash
echo "cargo 1.88.0"
if [ "$1" = "install" ]; then
  printf 'cargo %s\n' "$*" >> "${FAKE_CARGO_INSTALL_LOG:-/dev/null}"
  printf '#!/usr/bin/env bash\necho "ast-grep 0.45.3"\n' > "$(dirname "$0")/ast-grep"
  chmod +x "$(dirname "$0")/ast-grep"
fi
exit 0
FAKECARGO_INSTALL
chmod +x "$TMPHOME/fakebin/cargo"
set +e
PATH="$TMPHOME/fakebin:$PATH" bash "$INSTALL_SH" > /tmp/smoke9b.log 2>&1
EC9B=$?
set -e
if [ "$EC9B" -eq 0 ]; then
  pass "install survives when only cargo can provision ast-grep"
else
  fail "install survives when only cargo can provision ast-grep (exit=$EC9B)"; sed 's/^/    /' /tmp/smoke9b.log
fi
# The exact argv is the guard: crate name, pinned version and --locked all originate in the
# provenance table; a pin bump or rename that breaks any one of them shows up on this line.
assert_contains "$FAKE_CARGO_INSTALL_LOG" "cargo install ast-grep --version 0.45.3 --locked" "cargo fallback installs the provenance crate at the pinned version"
assert_not_contains "$FAKE_CARGO_INSTALL_LOG" "ast-grep-cli" "fallback never names a crate the registry does not have"
assert_contains "$HOME/.local/share/cortexyoung/manifest" "ast_grep_bin:" "cargo-installed ast-grep is claimed in the manifest"
# Restore correct fakes (both the binary the fake cargo rewrote and the default cargo stub)
cat > "$TMPHOME/fakebin/ast-grep" <<'FAKEAG_RESTORED2'
#!/usr/bin/env bash
echo "ast-grep 0.45.3"
FAKEAG_RESTORED2
chmod +x "$TMPHOME/fakebin/ast-grep"
cat > "$TMPHOME/fakebin/cargo" <<'FAKECARGO_STUB3'
#!/usr/bin/env bash
echo "cargo 1.88.0"
if [ -n "${FAKE_CARGO_LOG:-}" ] && [ "$1" = "build" ]; then
  printf 'cargo %s\n' "$*" >> "$FAKE_CARGO_LOG"
fi
exit 0
FAKECARGO_STUB3
chmod +x "$TMPHOME/fakebin/cargo"

# ── 10. manifest v1 -> v2 migration ───────────────────────────────
echo "--- Test 10: manifest v1 -> v2 migration ---"
MF="$HOME/.local/share/cortexyoung/manifest"
mkdir -p "$(dirname "$MF")"
# Use a dummy xg path so that legacy_xg_bin does not point to the mock xg (which must remain preserved)
printf 'xg_bin:%s\nskill:%s\n' "/tmp/fake-xg-$$" "$HOME/.claude/skills/xgrep/SKILL.md" > "$MF"
bash "$INSTALL_SH" --force > /tmp/smoke10.log 2>&1 || true
assert_contains "$MF" "manifest_version:2" "manifest_version recorded"
assert_contains "$MF" "legacy_xg_bin:" "xg_bin migrated to legacy_xg_bin"
assert_contains "$MF" "skill_xgrep:" "skill migrated to skill_xgrep"
assert_contains "$MF" "cort_bin:" "cort_bin recorded"
assert_not_contains "$MF" "^xg_bin:" "old xg_bin key removed"
assert_file_exists "$HOME/.cargo/bin/xg" "migration never deletes the pre-existing xg"

# ── 11. sg is not ast-grep ───────────────────────────────────────
echo "--- Test 11: an unrelated sg on PATH is not mistaken for ast-grep ---"
cat > "$TMPHOME/fakebin/sg" <<'FAKESG'
#!/usr/bin/env bash
echo "sg from shadow-utils"
FAKESG
chmod +x "$TMPHOME/fakebin/sg"
PATH="$TMPHOME/fakebin:$PATH" bash "$INSTALL_SH" --check > /tmp/smoke11.log 2>&1 || true
assert_not_contains /tmp/smoke11.log "ast-grep: $TMPHOME/fakebin/sg" "sg is never adopted as ast-grep"
rm -f "$TMPHOME/fakebin/sg"

# ── 12. two-skill rollback ───────────────────────────────────────
# The two destinations used to be the ast-grep skill and the xgrep skill; xgrep was retired on
# 2026-09-10, so the second destination is now the Codex copy of the same source. The property
# under test is unchanged and is about ORDER, not about which skills they are: every destination
# is preflighted before ANY of them is written, so a collision on the second must leave the first
# absent. Deploy-then-check would leave a half-installed pair behind.
echo "--- Test 12: a collision on the second skill rolls back both ---"
fresh_home_with_files_but_no_manifest
rm -f "$HOME/.claude/skills/cort/SKILL.md" "$HOME/.codex/skills/cort/SKILL.md"
mkdir -p "$HOME/.codex/skills/cort"
printf -- '---\nname: ast-grep\n---\nuser custom, unmanaged\n' > "$HOME/.codex/skills/cort/SKILL.md"
set +e
bash "$INSTALL_SH" > /tmp/smoke12.log 2>&1
EC12=$?
set -e
if [ "$EC12" -ne 0 ]; then pass "two-skill preflight refuses"; else fail "two-skill preflight refuses"; fi
assert_file_not_exists "$HOME/.claude/skills/cort/SKILL.md" "first skill was not deployed before the second preflight failed"
assert_contains "$HOME/.codex/skills/cort/SKILL.md" "user custom" "unmanaged file untouched"

# ── 13. uninstall v2-owned artifacts ─────────────────────────────
echo "--- Test 13: uninstall removes only v2-owned artifacts ---"
bash "$INSTALL_SH" --force > /dev/null 2>&1
bash "$INSTALL_SH" --uninstall > /tmp/smoke13.log 2>&1
assert_file_not_exists "$HOME/.claude/skills/cort/SKILL.md" "ast-grep skill removed"
# cort shim may be in cargo/bin or local/bin depending on BIN_DIR
if [ -f "$HOME/.local/bin/cort" ]; then fail "cort shim removed (found $HOME/.local/bin/cort)"; else pass "cort shim removed"; fi
if [ -f "$HOME/.cargo/bin/cort" ]; then fail "cort payload shim still in cargo bin"; else pass "cort shim not in cargo bin (or removed)"; fi
assert_file_not_exists "$HOME/.local/share/cortexyoung/cort/cort" "cort payload removed"
assert_file_not_exists "$HOME/.claude/skills/cort/$STAMP_NAME" "manifest path removes the stamp too"
assert_file_exists "$HOME/.cargo/bin/xg" "pre-existing xg preserved"

# ── 13b. a retired xgrep leftover is still removable ─────────────
# Nothing in this installer can create one any more (the xgrep skill was retired on 2026-09-10),
# which is exactly why this test builds one by hand. A machine that took the old --with-xgrep has
# the file, the stamp and the manifest key; dropping the install path while leaving that machine
# unable to get clean would be the actual regression, so the removal side is pinned even though
# the creation side is gone. --check must name the leftover WITHOUT reporting it as missing on
# the machines that never had one -- "NOT INSTALLED" about a retired artifact is what sent people
# hunting for a flag that no longer exists.
echo "--- Test 13b: uninstall removes a retired xgrep skill it once deployed ---"
fresh_home_with_files_but_no_manifest
bash "$INSTALL_SH" --force > /dev/null 2>&1
LEFTOVER="$HOME/.claude/skills/xgrep/SKILL.md"
mkdir -p "$(dirname "$LEFTOVER")"
printf -- '---\nname: xgrep\n---\nretired body\n' > "$LEFTOVER"
printf '%s\nskill_sha256:%s\n' "$MANAGED_SIGNATURE" \
  "$(sha256sum "$LEFTOVER" | awk '{print $1}')" > "$(dirname "$LEFTOVER")/$STAMP_NAME"
printf 'skill_xgrep:%s\n' "$LEFTOVER" >> "$HOME/.local/share/cortexyoung/manifest"
bash "$INSTALL_SH" --check > /tmp/smoke13b.log 2>&1 || true
assert_contains /tmp/smoke13b.log "RETIRED" "--check names the leftover"
bash "$INSTALL_SH" --uninstall > /tmp/smoke13b-un.log 2>&1
assert_file_not_exists "$LEFTOVER" "retired xgrep skill removed by uninstall"
assert_file_not_exists "$(dirname "$LEFTOVER")/$STAMP_NAME" "its stamp goes with it"
assert_file_exists "$HOME/.cargo/bin/xg" "removing the skill never touches the machine's own xg"
# A machine that never took the opt-in must hear nothing at all about it.
fresh_home_with_files_but_no_manifest
bash "$INSTALL_SH" --force > /dev/null 2>&1
bash "$INSTALL_SH" --check > /tmp/smoke13c.log 2>&1 || true
assert_not_contains /tmp/smoke13c.log "xgrep" "--check is silent about xgrep on a machine that never had it"

# ── 14. DB interrupt recovery ────────────────────────────────────
echo "--- Test 14: an interrupted index leaves the previous db readable ---"
PROJ="$TMPHOME/proj"; mkdir -p "$PROJ/src"
# A Rust fixture: this repo indexes Rust, and the test must not need a TypeScript grammar to prove
# that a killed index leaves the previous database readable.
printf 'fn a() -> i32 { 1 }\n' > "$PROJ/src/a.rs"
# Use the real ast-grep and the real (Rust) cort — remove fakebin from PATH here
REAL_PATH="$ORIGINAL_PATH"
HOST_AG_EXPECTED="0.45.3"
CORT_BIN_UNDER_TEST="$REPO_ROOT/rust/target/release/cort"
if [ ! -x "$CORT_BIN_UNDER_TEST" ]; then
  echo "  SKIP: rust/target/release/cort not built (run cargo build --release first)"
  CORT_BIN_UNDER_TEST=""
fi
# Resolve the real ast-grep the same way the product does — through PATH, minus the fakes this
# script put there. No host-specific absolute paths: an installer-provisioned binary is the only
# thing that may be used here, and if it is absent the test says SKIP rather than guessing.
HOST_AG="$(PATH="$REAL_PATH" command -v ast-grep 2>/dev/null || true)"
if [ ! -x "$HOST_AG" ]; then
  echo "  SKIP: no real ast-grep on PATH (run ./install.sh); Test 14 needs a working parser"
  HOST_AG=""
fi
T14_RUNS=1
if [ -z "$CORT_BIN_UNDER_TEST" ] || [ -z "$HOST_AG" ]; then T14_RUNS=0; fi
if [ -n "$HOST_AG" ] && [ -n "$CORT_BIN_UNDER_TEST" ]; then
  AG_VER="$("$HOST_AG" --version 2>/dev/null | awk '{print $2}')"
  if [ "$AG_VER" != "$HOST_AG_EXPECTED" ]; then
    fail "real ast-grep on PATH is $AG_VER, not the pinned $HOST_AG_EXPECTED ($HOST_AG)"
  else
    pass "real ast-grep is the pinned version ($AG_VER)"
  fi
fi
# Index the fixture project with the host ast-grep (fakebin must not shadow it)
if [ "$T14_RUNS" = "1" ]; then
  ( cd "$PROJ" && PATH="$REAL_PATH" CORT_AST_GREP_BIN="$HOST_AG" "$CORT_BIN_UNDER_TEST" index . > /dev/null 2>&1 )
fi
chunk_count() {
  [ "$T14_RUNS" = "1" ] || { echo ""; return; }
  ( cd "$PROJ" && PATH="$REAL_PATH" CORT_AST_GREP_BIN="$HOST_AG" \
      "$CORT_BIN_UNDER_TEST" status . 2>/dev/null ) \
    | sed -n 's/.*"chunks": *\([0-9][0-9]*\).*/\1/p' | head -1
}
BEFORE="$(chunk_count)"
if [ "$T14_RUNS" != "1" ]; then
  pass "baseline index readable (skipped: cort binary or pinned ast-grep unavailable)"
elif [ -n "$BEFORE" ] && [ "$BEFORE" -gt 0 ]; then
  pass "baseline index readable ($BEFORE chunks)"
else
  fail "baseline index readable (got '$BEFORE')"
fi
for i in $(seq 1 40); do printf 'fn f%d() -> i32 { %d }\n' "$i" "$i" > "$PROJ/src/f$i.rs"; done
if [ "$T14_RUNS" = "1" ]; then
  ( cd "$PROJ" && PATH="$REAL_PATH" CORT_AST_GREP_BIN="$HOST_AG" "$CORT_BIN_UNDER_TEST" index . > /dev/null 2>&1 & IDX=$!; sleep 0.2; kill -9 $IDX 2>/dev/null; wait $IDX 2>/dev/null ) || true
fi
AFTER="$(chunk_count)"
# A killed full index either rolled back (AFTER == BEFORE) or had already committed
# (AFTER > BEFORE). What must never happen is an unreadable or truncated database.
if [ "$T14_RUNS" != "1" ]; then
  pass "db intact after a killed index (skipped: cort binary or pinned ast-grep unavailable)"
elif [ -n "$AFTER" ] && [ "$AFTER" -ge "$BEFORE" ]; then
  pass "db intact after a killed index (before=$BEFORE after=$AFTER)"
else
  fail "db intact after a killed index (before=$BEFORE after='$AFTER')"
fi

echo "--- Test 15: install rebuilds even though a release binary already exists (F-02) ---"
# Fresh HOME, no install: the install below IS the test (it must run, not decline).
fresh_home
PREBUILT="$REPO_ROOT/rust/target/release/cort"
if [ ! -x "$PREBUILT" ]; then
  pass "skipped: no prebuilt binary for the existence check to be fooled by"
else
  : > "$TMPHOME/cargo-build.log"
  FAKE_CARGO_LOG="$TMPHOME/cargo-build.log" \
    PATH="$TMPHOME/fakebin:$HOME/.cargo/bin:$ORIGINAL_PATH" \
    bash "$REPO_ROOT/install.sh" > "$TMPHOME/test15.out" 2>&1 || true
  if grep -q "build --release --locked" "$TMPHOME/cargo-build.log"; then
    pass "cargo build --release --locked runs with a prebuilt binary present"
  else
    fail "cargo build --release --locked runs with a prebuilt binary present (log empty)"
  fi
  if grep -q "installed cort" "$TMPHOME/test15.out"; then
    pass "install completed with a prebuilt binary present"
  else
    fail "install completed with a prebuilt binary present (see $TMPHOME/test15.out)"
  fi
fi

echo "--- Test 16: the same routing skill is deployed for Codex ---"
fresh_home_with_install
CODEX_DEST="$HOME/.codex/skills/cort/SKILL.md"
CLAUDE_DEST="$HOME/.claude/skills/cort/SKILL.md"
assert_file_exists "$CODEX_DEST" "codex skill deployed"
assert_not_contains "$CODEX_DEST" "$MANAGED_SIGNATURE" "codex SKILL.md holds no installer bookkeeping"
assert_frontmatter_first "$CODEX_DEST" "codex skill keeps its YAML fence on line 1"
assert_frontmatter_keys_only "$CODEX_DEST" "codex frontmatter holds only YAML keys"
assert_skill_claimed "$CODEX_DEST" "codex skill claimed by its own stamp"
if cmp -s "$CODEX_DEST" "$CLAUDE_DEST"; then
  pass "claude and codex skill copies are byte-identical (one source of truth)"
else
  fail "claude and codex skill copies are byte-identical"
fi
assert_contains "$HOME/.local/share/cortexyoung/manifest" "skill_cort_codex:" "manifest records the codex skill"
# A bare rerun hands off to cort_upgrade since Task 0: the stamp must still be exactly one hash
# afterwards, and the skill still pristine — upgrade policy keeps an unedited skill idempotent.
set +e
bash "$INSTALL_SH" > /tmp/smoke16.log 2>&1; EC16R=$?
set -e
if grep -q '^skill_cort_codex: ' /tmp/smoke16.log; then pass "rerun on an installed machine hands off to cort_upgrade"; else fail "rerun did not hand off (exit $EC16R)"; fi
if [ "$(grep -c '^skill_sha256:' "$(dirname "$CODEX_DEST")/$STAMP_NAME")" = "1" ]; then
  pass "a handed-off rerun duplicates no codex stamp hash"
else
  fail "a handed-off rerun touched the codex stamp"
fi
assert_pristine_skill "$CODEX_DEST" "$REPO_ROOT/skills/cort/SKILL.md" "codex skill still pristine after a handed-off rerun"
# The collision refusal below needs preflight to run, which the hand-off precedes: drop
# installer memory (files stay) so the bare install proceeds to the collision.
rm -f "$HOME/.local/share/cortexyoung/manifest"
# An unmanaged file in the Codex home must be refused, and refused before anything is mutated.
printf 'my own codex skill, do not touch\n' > "$CODEX_DEST"
set +e
bash "$INSTALL_SH" > /tmp/smoke16b.log 2>&1; EC16=$?
set -e
if [ "$EC16" -ne 0 ] && grep -q "unmanaged.*collision" /tmp/smoke16b.log; then
  pass "unmanaged codex skill collision refused"
else
  fail "unmanaged codex skill collision refused (exit=$EC16)"
fi
assert_contains "$CODEX_DEST" "my own codex skill" "unmanaged codex file untouched after refusal"
assert_pristine_skill "$CLAUDE_DEST" "$REPO_ROOT/skills/cort/SKILL.md" "claude skill untouched by the codex refusal"
bash "$INSTALL_SH" --force > /tmp/smoke16c.log 2>&1; cat /tmp/smoke16c.log | sed 's/^/    /' > /dev/null
assert_pristine_skill "$CODEX_DEST" "$REPO_ROOT/skills/cort/SKILL.md" "codex skill adopted with --force"
assert_skill_claimed "$CODEX_DEST" "--force on the codex home re-claims the new bytes"
# uninstall removes the managed copy and never the other home's
bash "$INSTALL_SH" --uninstall > /tmp/smoke16d.log 2>&1; cat /tmp/smoke16d.log | sed 's/^/    /' > /dev/null
if [ -f "$CODEX_DEST" ]; then fail "codex skill removed on uninstall"; else pass "codex skill removed on uninstall"; fi
assert_file_not_exists "$(dirname "$CODEX_DEST")/$STAMP_NAME" "no orphan stamp left behind on uninstall"
# The fake ast-grep on PATH was already present — never an installer asset. An installer that
# claims it in the manifest makes THIS uninstall delete it (found the hard way while deploying:
# install -> uninstall -> reinstall then died at `ast-grep version mismatch` because the fake
# had been eaten). Surviving the uninstall is the contract.
assert_file_exists "$TMPHOME/fakebin/ast-grep" "uninstall never deletes an ast-grep it did not install"
# The directory itself may legitimately survive: --force in the test above left a .bak of the
# user's own file there, and uninstall must not eat backups it did not make.
if [ -f "$(dirname "$CODEX_DEST")/$STAMP_NAME" ]; then
  fail "the stamp is removed before the directory is even considered for rmdir"
else
  pass "the stamp is removed before the directory is even considered for rmdir"
fi

# ── 17. the shape the previous installer wrote must be repaired, not reported "up to date" ──
echo "--- Test 17: the two legacy in-document marker shapes are repaired ---"
fresh_home_with_files_but_no_manifest
LEGACY_SKILL="$HOME/.claude/skills/cort/SKILL.md"
SRC_SKILL="$REPO_ROOT/skills/cort/SKILL.md"

# Shape A (install.sh up to F-15): marker above the fence. Both loaders then skip the whole skill.
{ echo "$MANAGED_SIGNATURE"; cat "$SRC_SKILL"; } > "$LEGACY_SKILL"
if [ "$(head -n 1 "$LEGACY_SKILL")" = "$MANAGED_SIGNATURE" ]; then
  pass "fixture reproduces legacy shape A (marker above the fence)"
else
  fail "fixture reproduces legacy shape A"
fi
rm -f "$(dirname "$LEGACY_SKILL")/$STAMP_NAME"
bash "$INSTALL_SH" > /tmp/smoke17.log 2>&1; cat /tmp/smoke17.log | sed 's/^/    /' > /dev/null
if grep -q "repaired skill" /tmp/smoke17.log; then
  pass "rerun repairs legacy shape A (a hash match must not excuse the shape)"
else
  fail "rerun repairs legacy shape A"
fi
assert_pristine_skill "$LEGACY_SKILL" "$SRC_SKILL" "legacy shape A upgraded to the pristine document"
assert_skill_claimed "$LEGACY_SKILL" "legacy shape A ownership moved into the stamp"

# Shape B (install.sh F-16): marker as a YAML comment inside the frontmatter. Loaders accept it,
# the documented shape does not: the block is for keys, and the installer had to delete that line
# again before every hash comparison.
awk -v sig="$MANAGED_SIGNATURE" 'NR==1{print; print "# " sig; next} {print}' "$SRC_SKILL" > "$LEGACY_SKILL.tmp" \
  && mv "$LEGACY_SKILL.tmp" "$LEGACY_SKILL"
if [ "$(head -n 2 "$LEGACY_SKILL" | tail -n 1)" = "# $MANAGED_SIGNATURE" ]; then
  pass "fixture reproduces legacy shape B (marker inside the frontmatter)"
else
  fail "fixture reproduces legacy shape B"
fi
assert_frontmatter_keys_only_rejects "$LEGACY_SKILL" "the key-only gate rejects shape B, so it can catch it"
# Shape A's repair above was a full install, so installer memory is back — drop it again,
# or this bare install declines instead of repairing.
rm -f "$HOME/.local/share/cortexyoung/manifest"
bash "$INSTALL_SH" > /tmp/smoke17b.log 2>&1; cat /tmp/smoke17b.log | sed 's/^/    /' > /dev/null
if grep -q "repaired skill" /tmp/smoke17b.log; then
  pass "rerun repairs legacy shape B"
else
  fail "rerun repairs legacy shape B"
fi
assert_pristine_skill "$LEGACY_SKILL" "$SRC_SKILL" "legacy shape B upgraded to the pristine document"
assert_skill_claimed "$LEGACY_SKILL" "legacy shape B ownership moved into the stamp"
# The strongest form of the assertion, when the real loader is available: does the deployed text
# actually reach a Codex prompt? Skipped (never faked) where codex is not installed, e.g. CI.
# Derived, not hardcoded: the probe used to be a literal phrase from the description, so editing
# the prose failed this test even when the loader was reading the file perfectly. Take whatever the
# source says instead — the assertion stays "does the deployed text reach a real prompt", which is
# the F-16 failure mode, and nothing else.
SKILL_PROBE="$(awk '/^description: /{sub(/^description: /,""); print substr($0,1,48); exit}' "$SRC_SKILL")"
if [ -z "$SKILL_PROBE" ]; then
  fail "could not derive a probe string from $SRC_SKILL"
else
  echo "    probe: ${SKILL_PROBE}..."
fi
if command -v codex >/dev/null 2>&1; then
  # Resolve the same way install.sh does, so the probe reads the home the skill was written to.
  codex_probe_home="${CODEX_HOME:-$HOME/.codex}"
  PROMPT_INPUT="$(CODEX_HOME="$codex_probe_home" codex debug prompt-input 'smoke probe' 2>/dev/null || true)"
  if [ -z "$PROMPT_INPUT" ]; then
    echo "  SKIP: codex prompt-input returned nothing; loader visibility not exercised"
  # A here-string, not a pipe: grep -q exits at the first match, and under pipefail the writer's
  # SIGPIPE on a prompt past the pipe buffer (~90 KB with Codex 0.164) failed this half the time.
  # Codex 0.180 leaves descriptions out by default (`omit_skill_descriptions`): the skill is then
  # listed by name and file alone, which is still the loader having accepted it.
  elif grep -qF -- "$SKILL_PROBE" <<<"$PROMPT_INPUT" \
    || grep -qE -- '- cort: \(file: [^)]*cort/SKILL\.md\)' <<<"$PROMPT_INPUT"; then
    pass "deployed skill is visible in a real Codex prompt (loader accepted it)"
  else
    fail "deployed skill is on disk but invisible to the Codex loader"
  fi
else
  echo "  SKIP: codex not installed; loader visibility not exercised"
fi

echo "--- Test 18: the deploy log dates every change of the deployed bytes ---"
fresh_home_with_files_but_no_manifest
DEPLOY_LOG_FILE="$XDG_DATA_HOME/cortexyoung/deploy.log"
AG_DEST="$HOME/.claude/skills/cort/SKILL.md"
if [ -f "$DEPLOY_LOG_FILE" ]; then
  pass "install writes a deploy log"
else
  fail "install writes a deploy log ($DEPLOY_LOG_FILE)"
fi
LINES_BEFORE="$(wc -l < "$DEPLOY_LOG_FILE" 2>/dev/null || echo 0)"
bash "$INSTALL_SH" > /tmp/smoke18a.log 2>&1
LINES_AFTER="$(wc -l < "$DEPLOY_LOG_FILE" 2>/dev/null || echo 0)"
if [ "$LINES_BEFORE" = "$LINES_AFTER" ]; then
  pass "a redeploy of identical bytes appends nothing (the log records changes, not runs)"
else
  fail "a redeploy appended a line: $LINES_BEFORE -> $LINES_AFTER"
fi
# A body-only edit is the case the transcript-grep method cannot see: the frontmatter description is
# untouched, so only the sha moves. The log has to catch exactly this.
DESC_BEFORE="$(sed -n 3p "$AG_DEST")"
# This is the one assertion that has to dirty a tracked file in the developer's own tree, because
# install.sh reads the skill from the repo it lives in. Restore it from a byte copy taken here --
# never with `git checkout --`, which discards whatever uncommitted edit the developer had in that
# file (it silently ate one on 2026-09-03) -- and arm a trap so an interrupt cannot leave the
# appended line behind either.
AG_SRC="$REPO_ROOT/skills/cort/SKILL.md"
AG_SRC_BACKUP="$(mktemp)"
cp "$AG_SRC" "$AG_SRC_BACKUP"
trap 'cp -f "$AG_SRC_BACKUP" "$AG_SRC" 2>/dev/null || true; rm -f "$AG_SRC_BACKUP"; rm -rf "$SMOKE_ROOT"' EXIT
printf "\nA line appended by the smoke test.\n" >> "$AG_SRC"
# Same memory problem as shape B above: the 798 redeploy was a full install. Drop it so
# this bare install redeploys (and logs) instead of declining.
rm -f "$HOME/.local/share/cortexyoung/manifest"
bash "$INSTALL_SH" > /tmp/smoke18b.log 2>&1
cp -f "$AG_SRC_BACKUP" "$AG_SRC"
LINES_EDITED="$(wc -l < "$DEPLOY_LOG_FILE" 2>/dev/null || echo 0)"
if [ "$LINES_EDITED" -gt "$LINES_AFTER" ]; then
  pass "a body-only edit appends a line even though the description never changed"
else
  fail "a body-only edit was not logged: $LINES_AFTER -> $LINES_EDITED"
fi
if [ "$(sed -n 3p "$AG_DEST")" = "$DESC_BEFORE" ]; then
  pass "the description really was byte-identical across that edit (the blind spot is reproduced)"
else
  fail "fixture did not reproduce a body-only edit"
fi
LAST_LINE="$(tail -n 1 "$DEPLOY_LOG_FILE")"
if grep -qE "^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:+-]+	[0-9a-f]{64}	/" <<< "$LAST_LINE"; then
  pass "each line is <iso8601> <sha256> <dest>, tab separated"
else
  fail "deploy log line shape: $LAST_LINE"
fi

# ── 19. --check names the stale binary, never the settings file ───
# `hook-install --status` resolves an unreadable or unparsable settings.json to `wired: false`
# instead of failing, so the failure branch is only ever reached by a cort that cannot run the
# subcommand. It used to print "could not read <settings.json>", which is the one file that is
# provably not at fault -- a wrong pointer in the check whose whole job is to stop the hook going
# down silently. Reproduced with a double that answers the way a pre-hook-install binary does.
echo "--- Test 19: --check blames the binary, not settings.json ---"
# Needs an installed machine (manifest + wired hooks); --check itself never declines.
fresh_home_with_install
# The double has to stand where the *managed* binary stands, not merely earlier in PATH: --check
# asks the binary the manifest records, because that is the one `deploy_hook` wired into
# settings.json. A stale copy on PATH is the case that must NOT be consulted, and it gets its own
# assertion below.
MANAGED_CORT="$(grep '^cort_bin:' "$HOME/.local/share/cortexyoung/manifest" | tail -1 | cut -d: -f2-)"
cp "$MANAGED_CORT" "$TMPHOME/cort.real"
cat > "$MANAGED_CORT" <<'FAKESTALECORT'
#!/usr/bin/env bash
# A cort from before `hook-install` existed: unknown subcommand on stderr, non-zero exit.
if [ "$1" = "hook-install" ]; then
  echo '{"detail":{"command":"hook-install"},"error":"unknown_command"}' >&2
  exit 2
fi
echo "cort 0.1.0 (rust)"
FAKESTALECORT
chmod +x "$MANAGED_CORT"
bash "$INSTALL_SH" --check > /tmp/smoke19.log 2>&1 || true
if grep -q "predates hook-install" /tmp/smoke19.log; then
  pass "--check names the stale binary as the cause"
else
  fail "--check does not name the stale binary"; sed 's/^/    /' /tmp/smoke19.log
fi
if grep -q "hook: could not read" /tmp/smoke19.log; then
  fail "--check still blames settings.json for a stale-binary failure"
else
  pass "--check no longer blames settings.json for a stale-binary failure"
fi
assert_contains /tmp/smoke19.log "indexes: compatibility unknown (unparsable verdict)" \
  "--check reads an unparsable verdict as unknown, never as current"
assert_not_contains /tmp/smoke19.log "schema and extractor current" \
  "--check must not claim compatibility it could not establish"

# The three positive arms were reachable by no test at all: an unconditional
# `echo "compatibility unknown (unparsable verdict)"` in do_check passed the whole suite. A double
# that speaks the real four-field contract pins the parse as well as the message -- if `read` split
# the fields wrongly the counts would come out swapped or empty.
cat > "$MANAGED_CORT" <<'FAKEVERDICTCORT'
#!/usr/bin/env bash
if [ "$1" = "hook-install" ]; then
  echo '{"detail":{"command":"hook-install"},"error":"unknown_command"}' >&2
  exit 2
fi
if [ "$1" = "projects" ] && [ "$2" = "--verdict" ]; then
  printf 'indexes\tdrifted\t2\t1\n'
  exit 0
fi
echo "cort 0.1.0 (rust)"
FAKEVERDICTCORT
chmod +x "$MANAGED_CORT"
bash "$INSTALL_SH" --check > /tmp/smoke19b.log 2>&1 || true
assert_contains /tmp/smoke19b.log "indexes: 2 owe a full rebuild, 1 unreadable" \
  "--check parses all four verdict fields and reports both counts"

# A truncated line keeps a valid two-field prefix. Reading that as "current" is the same class of
# lie this axis exists to remove, so it must fail closed.
cat > "$MANAGED_CORT" <<'FAKETRUNCCORT'
#!/usr/bin/env bash
if [ "$1" = "hook-install" ]; then
  echo '{"detail":{"command":"hook-install"},"error":"unknown_command"}' >&2
  exit 2
fi
if [ "$1" = "projects" ] && [ "$2" = "--verdict" ]; then
  printf 'indexes\tcompatible\n'
  exit 0
fi
echo "cort 0.1.0 (rust)"
FAKETRUNCCORT
chmod +x "$MANAGED_CORT"
bash "$INSTALL_SH" --check > /tmp/smoke19c.log 2>&1 || true
assert_contains /tmp/smoke19c.log "indexes: compatibility unknown (unparsable verdict)" \
  "a truncated verdict with a valid prefix fails closed"
assert_not_contains /tmp/smoke19c.log "schema and extractor current" \
  "a truncated verdict must never be read as current"

# Counts that are not numbers. The word/count consistency check alone lets these through -- it only
# compares against 0 -- so without the numeric guard `--check` prints "x built by a superseded
# schema or extractor, y unreadable" as though it were a measurement.
cat > "$MANAGED_CORT" <<'FAKEJUNKCOUNTCORT'
#!/usr/bin/env bash
if [ "$1" = "hook-install" ]; then
  echo '{"detail":{"command":"hook-install"},"error":"unknown_command"}' >&2
  exit 2
fi
if [ "$1" = "projects" ] && [ "$2" = "--verdict" ]; then
  printf 'indexes\tdrifted\tx\ty\n'
  exit 0
fi
echo "cort 0.1.0 (rust)"
FAKEJUNKCOUNTCORT
chmod +x "$MANAGED_CORT"
bash "$INSTALL_SH" --check > /tmp/smoke19d.log 2>&1 || true
assert_contains /tmp/smoke19d.log "indexes: compatibility unknown (unparsable verdict)" \
  "counts that are not numbers fail closed"
assert_not_contains /tmp/smoke19d.log "x owe a full rebuild" \
  "--check must not print a non-numeric count as a measurement"

# The key-set verb needs a real caller today, not just a future one: --check reports manifest keys
# no release knows, advisory only. Back the manifest up first — the unknown key is a probe, not
# state to keep — and restore it afterwards, or every later --check in this suite would nag about
# it.
MANIFEST_BACKUP="$(mktemp)"
cp "$HOME/.local/share/cortexyoung/manifest" "$MANIFEST_BACKUP"
printf 'future_key:some-value\n' >> "$HOME/.local/share/cortexyoung/manifest"
cat > "$MANAGED_CORT" <<'FAKEKEYSCORT'
#!/usr/bin/env bash
if [ "$1" = "internal-manifest-keys" ]; then
  printf 'known\tmanifest_version\nknown\tcort_bin\n'
  exit 0
fi
echo "cort 0.1.0 (rust)"
FAKEKEYSCORT
chmod +x "$MANAGED_CORT"
bash "$INSTALL_SH" --check > /tmp/smoke19e.log 2>&1 || true
assert_contains /tmp/smoke19e.log "manifest: holds keys no release knows:" \
  "--check names manifest keys no release knows instead of silently passing them"
cp "$MANIFEST_BACKUP" "$HOME/.local/share/cortexyoung/manifest"
rm -f "$MANIFEST_BACKUP"

cp "$TMPHOME/cort.real" "$MANAGED_CORT"

# A newer cort earlier in PATH must not answer for the hook: the wired command names the managed
# binary, so a PATH copy that knows `hook-install` would have reported a healthy hook it never
# examined. The double here answers `wired: true` about a settings file it never read.
STALEBIN="$TMPHOME/pathbin"
mkdir -p "$STALEBIN"
cat > "$STALEBIN/cort" <<'FAKEPATHCORT'
#!/usr/bin/env bash
if [ "$1" = "hook-install" ]; then
  echo '{"settings":"/nowhere","wired":true,"command":"/somewhere/else/cort hook-suggest"}'
  exit 0
fi
echo "cort 0.1.0 (rust)"
FAKEPATHCORT
chmod +x "$STALEBIN/cort"
PATH="$STALEBIN:$PATH" bash "$INSTALL_SH" --check > /tmp/smoke19b.log 2>&1 || true
if grep -q "^claude-code/pre: $HOME/.claude/settings.json (wired)" /tmp/smoke19b.log; then
  pass "--check consults the managed binary, not a different cort earlier in PATH"
else
  fail "a PATH cort answered for the hook"; sed 's/^/    /' /tmp/smoke19b.log
fi

# Wired is not enough: it has to name the binary this installation manages.
python3 - "$HOME/.claude/settings.json" <<'REWIRE'
import json, sys
p = sys.argv[1]
d = json.load(open(p))
d["hooks"]["PreToolUse"][0]["hooks"][0]["command"] = "/some/other/cort hook-suggest"
json.dump(d, open(p, "w"), indent=2)
REWIRE
# Captured with `|| CHECK_RC=$?` rather than `; CHECK_RC=$?`: this file runs under `set -e`
# (line 2), so a plain call to a command that is *expected* to exit 1 kills the suite.
CHECK_RC=0
bash "$INSTALL_SH" --check > /tmp/smoke19c.log 2>&1 || CHECK_RC=$?
if grep -q "WIRED TO A DIFFERENT BINARY" /tmp/smoke19c.log; then
  pass "--check flags a hook wired to a cort it does not manage"
else
  fail "--check reported OK for a hook wired elsewhere"; sed 's/^/    /' /tmp/smoke19c.log
fi
# The message is not the contract -- the exit code is. `--check` reports through `ok=0`, and the
# rewrite from six independent calls to one loop is exactly the shape where that gets dropped: a
# `cmd | while read` loop runs in a subshell and its `ok=0` never reaches the caller. Nothing
# asserted this before, so the whole accounting could have gone silent while every line still read
# correctly.
if [ "$CHECK_RC" -ne 0 ]; then
  pass "--check exits non-zero when a hook is wired elsewhere"
else
  fail "--check printed the finding but exited 0 (ok=0 did not propagate out of the loop)"
fi
# And one bad entry must not collapse the others: they are separate entries in separate files
# and a single verdict would hide a partial install.
HEALTHY="$(grep -cE '^(claude-code|codex|kimi-code)/(pre|post): .* \(wired' /tmp/smoke19c.log || true)"
if [ "$HEALTHY" -ge 4 ]; then
  pass "the five healthy entries are still reported individually ($HEALTHY wired lines)"
else
  fail "one rewired entry collapsed the others ($HEALTHY wired lines)"; sed 's/^/    /' /tmp/smoke19c.log
fi
# No wiring restore: Test 20 below brings its own HOME, so nothing later reads this one.
rm -rf "$STALEBIN"

# ── 20. all sixteen wired entries, not just the one this file used to check ──
# Sixteen entries ship (`HOOK_TARGETS`): each of three harnesses has two tool events and recall --
# SessionStart for Claude Code and Codex, UserPromptSubmit for Kimi, which discards SessionStart
# output -- Claude Code and Codex also have the UserPromptSubmit reminder entry, and both get the
# SessionStart wake entry, Claude Code alone PreCompact snap, PostCompact continue and SessionEnd sleep (Claude Code 8,
# Codex 5, Kimi 3). Until 2026-09-03 every hook assertion in this
# file pointed at `~/.claude/settings.json` and at the pre event, so five of the six were deployed
# with no install-level test at all -- including both of Kimi's, whose file is a third TOML dialect,
# and both post events. A deploy path with no assertion is the failure mode this whole file exists
# for; `--check` reading green is not the same claim, because `--check` asks the same binary that
# wrote the entry.
echo "--- Test 20: all sixteen hook entries are deployed, per harness per shipped event ---"
fresh_home_with_install
CLAUDE_CFG="$HOME/.claude/settings.json"
assert_contains "$CLAUDE_CFG" "hook-remind --harness claude-code" "Claude Code prompt reminder is wired"
assert_contains "$CLAUDE_CFG" '"SessionStart"' "Claude Code has a SessionStart group"
assert_contains "$CLAUDE_CFG" "hook-recall --harness claude-code" "Claude Code recall is wired"
assert_contains "$CLAUDE_CFG" "hook-continue --harness claude-code" "Claude Code continue-after-compact is wired"
assert_contains "$CLAUDE_CFG" '"asyncRewake": true' "the continue entry can wake an idle session"
SESSION_COUNT="$(grep -c 'hook-recall --harness claude-code' "$CLAUDE_CFG" || true)"
if [ "$SESSION_COUNT" = "1" ]; then pass "Claude Code starts with exactly one recall entry"
else fail "Claude Code starts with $SESSION_COUNT recall entries"; fi
bash "$INSTALL_SH" --check > /tmp/smoke20check.log 2>&1 || true
assert_contains /tmp/smoke20check.log "claude-code/session: $CLAUDE_CFG (wired)" "--check reports Claude Code session wired"
# --force: the bare rerun declines since Task 0; explicit insistence still redeploys, and
# idempotence (exactly one entry per file) is what this test pins either way.
bash "$INSTALL_SH" --force > /tmp/smoke20.log 2>&1; sed 's/^/    /' /tmp/smoke20.log
CODEX_CFG="$HOME/.codex/config.toml"
KIMI_CFG="$HOME/.kimi-code/config.toml"
assert_file_exists "$CODEX_CFG" "Codex config.toml written by the hook deploy"
assert_file_exists "$KIMI_CFG"  "Kimi config.toml written by the hook deploy"
assert_contains "$CODEX_CFG" "[[hooks.UserPromptSubmit]]" "Codex has a UserPromptSubmit group"
assert_contains "$CODEX_CFG" "hook-remind --harness codex" "Codex prompt reminder is wired"
REMIND_COUNT="$(grep -c 'hook-remind --harness codex' "$CODEX_CFG" || true)"
if [ "$REMIND_COUNT" = "1" ]; then pass "Codex holds exactly one hook-remind entry"
else fail "Codex holds $REMIND_COUNT hook-remind entries"; fi
assert_not_contains "$KIMI_CFG" "hook-remind" "Kimi has no prompt reminder entry (its recall entry does it)"
for pair in "claude-code:$HOME/.claude/settings.json" "codex:$CODEX_CFG" "kimi-code:$KIMI_CFG"; do
  h="${pair%%:*}"; f="${pair#*:}"
  assert_contains "$f" "hook-suggest --harness $h" "$h pre-event wired in $(basename "$f")"
  assert_contains "$f" "hook-refresh --harness $h" "$h post-event wired in $(basename "$f")"
done
assert_contains "$CODEX_CFG" "[[hooks.SessionStart]]" "Codex has a SessionStart group"
assert_contains "$CODEX_CFG" "hook-recall --harness codex" "Codex recall is wired"
# A fresh home has no Codex trust record: wired, and Codex asks the user to review it on first start.
assert_contains /tmp/smoke20check.log "codex/session: $HOME/.codex/config.toml (wired, NOT TRUSTED" "--check reports Codex session wired and awaiting review"
assert_contains /tmp/smoke20check.log "codex/prompt: $HOME/.codex/config.toml (wired, NOT TRUSTED" "--check reports Codex prompt reminder wired and awaiting review"
assert_not_contains "$KIMI_CFG" "SessionStart" "Kimi has no SessionStart entry"
assert_contains "$KIMI_CFG" "hook-recall --harness kimi-code" "Kimi recall is wired"
assert_contains "$KIMI_CFG" 'event = "UserPromptSubmit"' "Kimi recall fires on UserPromptSubmit"
# The two TOML dialects are not each other. Codex nests its groups; Kimi is flat with the event as
# a field. Asserting the entry's own shape is what would catch a `--format` mixup that both files
# would otherwise absorb silently, since both are called config.toml.
assert_contains "$CODEX_CFG" "[[hooks.PreToolUse]]" "Codex got the nested dialect"
# The matcher is asserted as deployed, not as theorised. `Bash` is not a tool Codex has, and on
# 2026-09-03 that looked like the reason this machine never fired -- until a second machine on the
# same codex-cli 0.152.1, same tool vocabulary and a byte-identical entry turned up 417 fires. So
# the matcher is not an equality test against the tool name, and this pins what actually ships
# rather than what a string table suggested (docs/2026-09-03-installer-dedup-and-attribution.md §7).
assert_contains "$CODEX_CFG" 'matcher = "Bash"' "Codex's pre-event matcher is deployed as written"
# The refresh hook has to see shell edits too: a heredoc, a `sed -i` and a `git checkout` all change
# the tree and none of them is an `Edit`. A session that wrote through shell went two hours and three
# commits on 2026-09-03 without firing this hook once.
assert_contains "$CODEX_CFG" 'matcher = "Bash|Edit|Write|MultiEdit|NotebookEdit"' "the refresh matcher covers shell edits, not just the edit tools"
assert_contains "$KIMI_CFG"  'event = "PreToolUse"' "Kimi got the flat dialect with the event as a field"
assert_not_contains "$KIMI_CFG" "[[hooks.PreToolUse]]" "Kimi did not get Codex's nested shape"
# Kimi's matcher has to reach its structured Grep tool, which is the majority of that harness's
# search traffic; a Bash-only matcher there would miss recording most of the fires.
assert_contains "$KIMI_CFG" 'matcher = "Bash|Grep"' "Kimi's matcher covers its structured Grep tool"
# Idempotence, per file: a redeploy converges instead of stacking a second entry.
bash "$INSTALL_SH" --force > /dev/null 2>&1
for f in "$HOME/.claude/settings.json" "$CODEX_CFG" "$KIMI_CFG"; do
  n="$(grep -c "hook-suggest --harness" "$f" 2>/dev/null || echo 0)"
  if [ "$n" = "1" ]; then pass "$(basename "$f") holds exactly one pre-event entry after a redeploy"
  else fail "$(basename "$f") holds $n pre-event entries after a redeploy"; fi
done
SESSION_COUNT="$(grep -c 'hook-recall --harness claude-code' "$CLAUDE_CFG" || true)"
if [ "$SESSION_COUNT" = "1" ]; then pass "Claude Code holds exactly one recall entry after redeploy"
else fail "Claude Code holds $SESSION_COUNT recall entries after redeploy"; fi
# Simulate a pre-B2 install on this already installed machine: only pre/post are wired.
# The bare installer must hand off to cort_upgrade, whose hook repair calls --all.
"$HOME/.cargo/bin/cort" hook-install --settings "$CLAUDE_CFG" --remove >/dev/null
"$HOME/.cargo/bin/cort" hook-install --settings "$CLAUDE_CFG" --event pre --command "$HOME/.cargo/bin/cort hook-suggest --harness claude-code" >/dev/null
"$HOME/.cargo/bin/cort" hook-install --settings "$CLAUDE_CFG" --event post --command "$HOME/.cargo/bin/cort hook-refresh --harness claude-code" >/dev/null
assert_not_contains "$CLAUDE_CFG" "hook-recall" "pre-B2 fixture lacks recall"
UPGRADE_RC=0; bash "$INSTALL_SH" > /tmp/smoke20upgrade.log 2>&1 || UPGRADE_RC=$?
if [ "$UPGRADE_RC" = "0" ]; then pass "upgrade hand-off exits 0"; else fail "upgrade hand-off exited $UPGRADE_RC"; fi
assert_contains /tmp/smoke20upgrade.log "existing installation" "bare installer uses upgrade hand-off"
assert_contains "$CLAUDE_CFG" "hook-recall --harness claude-code" "upgrade adds Claude Code recall"
bash "$INSTALL_SH" --check > /tmp/smoke20upgradecheck.log 2>&1 && pass "--check OK after the upgrade hand-off" || fail "--check fails after the upgrade hand-off"
assert_contains /tmp/smoke20upgradecheck.log "claude-code/session: $CLAUDE_CFG (wired)" "--check reports session wired after the upgrade"
SESSION_COUNT="$(grep -c 'hook-recall --harness claude-code' "$CLAUDE_CFG" || true)"
if [ "$SESSION_COUNT" = "1" ]; then pass "upgrade adds exactly one recall entry"
else fail "upgrade left $SESSION_COUNT recall entries"; fi
# And uninstall hands all three files back. `--check` cannot see this: it asks about our entry, not
# about what we left behind in somebody else's file.
bash "$INSTALL_SH" --uninstall > /tmp/smoke20b.log 2>&1
for f in "$HOME/.claude/settings.json" "$CODEX_CFG" "$KIMI_CFG"; do
  if [ ! -f "$f" ]; then pass "$(basename "$f") unwired on uninstall (file absent)"; continue; fi
  assert_not_contains "$f" "hook-suggest --harness" "$(basename "$f"): pre-event unwired on uninstall"
  assert_not_contains "$f" "hook-refresh --harness" "$(basename "$f"): post-event unwired on uninstall"
  assert_not_contains "$f" "hook-recall --harness" "$(basename "$f"): session-event unwired on uninstall"
  assert_not_contains "$f" "hook-remind --harness" "$(basename "$f"): prompt-event unwired on uninstall"
done
# No wiring restore: Test 21 brings its own HOME and Test 22 gets a fresh one below, so
# nothing later reads this machine. (A bare reinstall here would decline since Task 0, and
# an unobserved `|| true` would be the false-green this file refuses to carry.)

# Foreign hooks and TOML comments belong to the user. Start with all three files present,
# then prove install and uninstall hand their exact original bytes back.
fresh_home
mkdir -p "$HOME/.codex" "$HOME/.kimi-code"
cat > "$HOME/.claude/settings.json" <<'FOREIGN_CLAUDE'
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "command": "foreign startup",
            "type": "command"
          }
        ]
      }
    ]
  }
}
FOREIGN_CLAUDE
cat > "$HOME/.codex/config.toml" <<'FOREIGN_CODEX'
# keep this Codex comment
approvals_reviewer = "user"

[[hooks.SessionStart]]
[[hooks.SessionStart.hooks]]
type = "command"
command = "foreign startup"
FOREIGN_CODEX
cat > "$HOME/.kimi-code/config.toml" <<'FOREIGN_KIMI'
# keep this Kimi comment
[[hooks]]
event = "SessionStart"
command = "foreign startup"
matcher = "startup"
FOREIGN_KIMI
cp "$HOME/.claude/settings.json" "$HOME/claude.before"
cp "$HOME/.codex/config.toml" "$HOME/codex.before"
cp "$HOME/.kimi-code/config.toml" "$HOME/kimi.before"
bash "$INSTALL_SH" > /tmp/smoke20foreign.log 2>&1
assert_contains "$HOME/.claude/settings.json" "hook-recall --harness claude-code" "recall installs beside a foreign SessionStart hook"
assert_contains "$HOME/.codex/config.toml" "hook-suggest --harness codex" "Codex wired beside its foreign SessionStart hook"
assert_contains "$HOME/.kimi-code/config.toml" "hook-suggest --harness kimi-code" "Kimi wired beside its foreign SessionStart hook"
bash "$INSTALL_SH" --uninstall > /tmp/smoke20foreignremove.log 2>&1
for pair in "claude:$HOME/.claude/settings.json" "codex:$HOME/.codex/config.toml" "kimi:$HOME/.kimi-code/config.toml"; do
  h="${pair%%:*}"; f="${pair#*:}"
  if cmp -s "$f" "$HOME/$h.before"; then pass "$h settings restored byte for byte"
  else fail "$h settings changed after install and uninstall"; fi
done

# ── 21. preflight runs before the manifest is touched ─────────────
# The comment at install.sh:1087 promises preflight runs "before any mutation". migrate_manifest_v2
# ran four lines above it, so an install that aborts in preflight left the manifest migrated and
# nothing else installed -- the first step of an upgrade violating its own ordering rule.
#
# TMPHOME at tests/install-smoke.sh:76 is shared. A fresh mktemp -d, not a clear of the shared one,
# so later (and earlier) blocks keep their HOME. Restore both HOME and XDG_DATA_HOME afterwards:
# install.sh:21 reads MANIFEST_DIR from XDG_DATA_HOME, which this file exported at line 78, so
# moving HOME alone leaves the installer writing a different tree than the assertion watches.
echo "--- Test 21: preflight runs before the manifest is touched ---"
_TASK4_ORIG_HOME="$HOME"
_TASK4_ORIG_XDG="$XDG_DATA_HOME"
_TASK4_ORIG_TMPHOME="$TMPHOME"
TMPHOME="$(mktemp -d)"; export HOME="$TMPHOME"
export XDG_DATA_HOME="$HOME/.local/share"
mkdir -p "$HOME/.local/share/cortexyoung"
printf 'xg_bin:/old/xg\nskill:/old/skill\n' > "$HOME/.local/share/cortexyoung/manifest"
# Dest without a stamp is the unmanaged-collision shape Test 4 already uses: preflight refuses.
# The plan's sketch called this "an unreadable skill source"; the source is the repo file, and
# the dest is what preflight_skill_at actually collides on (install.sh:398-431).
mkdir -p "$HOME/.claude/skills/cort"
printf 'not a skill, no frontmatter\n' > "$HOME/.claude/skills/cort/SKILL.md"
bash "$INSTALL_SH" >/tmp/smoke_preflight.log 2>&1 || true
if ! grep -q 'UNMANAGED\|collision' /tmp/smoke_preflight.log; then
  fail "the fixture did not abort the install (preflight adopted rather than refused)"
elif grep -q '^manifest_version:2' "$HOME/.local/share/cortexyoung/manifest"; then
  fail "the manifest was migrated before preflight decided whether to proceed"
else
  pass "preflight runs before the manifest is touched"
fi
rm -rf "$TMPHOME"
TMPHOME="$_TASK4_ORIG_TMPHOME"
export HOME="$_TASK4_ORIG_HOME"
export XDG_DATA_HOME="$_TASK4_ORIG_XDG"
unset _TASK4_ORIG_HOME _TASK4_ORIG_XDG _TASK4_ORIG_TMPHOME

# ── 22. two installers cannot interleave ─────────────────────────
# Per-file atomicity is not per-install atomicity: two installers can publish different generations
# of different artifacts. The lock is held for the whole mutating run, so the second waits rather
# than interleaving.
# "Blocked while held, completes after release" has no threshold to tune. An elapsed-time
# assertion does: a full install runs `cargo build --release --locked` (install.sh:741), so on a
# loaded machine an UNLOCKED install can exceed any threshold and pass -- and if it exceeds the
# `timeout`, the kill is swallowed by `|| true` and the elapsed time passes too, having never
# installed anything. Both are the false-green this project keeps paying for.
echo "--- Test 22: two installers cannot interleave ---"
# Own installed machine, but without installer memory: the installer under test must proceed
# (not decline) once the lock releases, so the completion assertion observes the lock.
fresh_home_with_files_but_no_manifest
if ! command -v flock >/dev/null 2>&1; then
  echo "  SKIP: flock unavailable"
else
  LOCK="$HOME/.local/share/cortexyoung/.install.lock"
  ACQUIRED="$(mktemp -u)"; DONE="$(mktemp -u)"
  ( flock -x 9; : > "$ACQUIRED"; sleep 8 ) 9>"$LOCK" &
  holder=$!
  for _ in $(seq 1 200); do
    if [ -e "$ACQUIRED" ]; then break; fi
    sleep 0.05
  done
  if [ ! -e "$ACQUIRED" ]; then
    fail "the probe never acquired the lock; every assertion below would be meaningless"
  fi

  ( bash "$INSTALL_SH" >/dev/null 2>&1; echo "$?" > "$DONE" ) &
  installer=$!
  sleep 2
  if [ -e "$DONE" ]; then
    fail "the installer completed while another process held the lock"
  else
    pass "the installer is blocked while the lock is held"
  fi
  wait "$holder" 2>/dev/null || true   # releases the lock
  for _ in $(seq 1 600); do
    if [ -e "$DONE" ]; then break; fi
    sleep 0.5
  done
  wait "$installer" 2>/dev/null || true
  if [ "$(cat "$DONE" 2>/dev/null || echo missing)" = "0" ]; then
    pass "and completes once the lock is released"
  else
    fail "the installer did not complete after release (status $(cat "$DONE" 2>/dev/null || echo missing))"
  fi
  rm -f "$ACQUIRED" "$DONE"
fi

# ── 23. install retires only cort's measure cron entry, configured or not ──
# `crontab` is per-user and system-wide, not HOME-scoped: the whole file runs against
# CORT_CRONTAB_FILE (exported near the top), never the real crontab.
echo "--- Test 23: install retires only cort's measure cron entry ---"
fresh_home_with_install
T23_CORT="$(grep "^cort_bin:" "$HOME/.local/share/cortexyoung/manifest" | head -n1 | cut -d: -f2-)"
T23_ORIG="$(mktemp)"
printf '# keep mine\n\n0 3 * * * /bin/backup --all\n' > "$T23_ORIG"
for configured in no yes; do
  cp "$T23_ORIG" "$CORT_CRONTAB_FILE"
  "$T23_CORT" measure cron --install --command-prefix "$T23_CORT" >/dev/null
  if [ "$configured" = yes ]; then
    export CORT_MEMORY_DIR="$HOME/.local/share/cortexyoung/memory"
    mkdir -p "$CORT_MEMORY_DIR"
    printf '{}\n' > "$CORT_MEMORY_DIR/turso-measure.json"
  fi
  ( set --; export SOURCE_ONLY=1
    # shellcheck disable=SC1090
    . "$INSTALL_SH"
    retire_measure_cron "$T23_CORT" ) >/dev/null 2>&1
  if cmp -s "$T23_ORIG" "$CORT_CRONTAB_FILE"; then
    pass "$configured measure config: install leaves foreign crontab byte-identical"
  else
    fail "$configured measure config: install did not retire only cort's entry"
  fi
  assert_not_contains "$CORT_CRONTAB_FILE" "measure record" "$configured measure config: no measure record entry remains"
  unset CORT_MEMORY_DIR
done
# The function alone proves nothing if the install stops calling it: a whole reinstall must too.
# --force, because a bare run on an installed machine hands off to cort_upgrade instead.
cp "$T23_ORIG" "$CORT_CRONTAB_FILE"
"$T23_CORT" measure cron --install --command-prefix "$T23_CORT" >/dev/null
if bash "$INSTALL_SH" --force > /tmp/smoke23.log 2>&1 && cmp -s "$T23_ORIG" "$CORT_CRONTAB_FILE"; then
  pass "a reinstall retires cort's entry and leaves the foreign crontab byte-identical"
else
  fail "a reinstall did not retire only cort's entry (see /tmp/smoke23.log)"
fi
# And the hand-off: cort_upgrade retires it too, but a current install exits before doing any work,
# so drift the installed binary first -- an appended byte leaves it runnable and its hash different.
cp "$T23_ORIG" "$CORT_CRONTAB_FILE"
"$T23_CORT" measure cron --install --command-prefix "$T23_CORT" >/dev/null
printf 'x' >> "$HOME/.local/share/cortexyoung/cort/cort"
bash "$INSTALL_SH" > /tmp/smoke23u.log 2>&1 || true
if grep -qF "existing installation — upgrading with" /tmp/smoke23u.log && cmp -s "$T23_ORIG" "$CORT_CRONTAB_FILE"; then
  pass "an upgrade retires cort's entry and leaves the foreign crontab byte-identical"
else
  fail "an upgrade did not retire only cort's entry (see /tmp/smoke23u.log)"
fi
rm -f "$T23_ORIG"
unset T23_CORT T23_ORIG

# ── 24. uninstall takes the cron entry out and hands the crontab back byte for byte ──
echo "--- Test 24: uninstall restores the foreign crontab exactly ---"
fresh_home_with_install
T24_ORIG="$(mktemp)"
printf '# mine\nMAILTO=me@example.com\n\n9 17 * * * /home/u/.cargo/bin/claudecat analyze\n\n0 3 * * * /bin/backup --all\n' > "$T24_ORIG"
cp "$T24_ORIG" "$CORT_CRONTAB_FILE"
T24_CORT="$(grep "^cort_bin:" "$HOME/.local/share/cortexyoung/manifest" | head -n1 | cut -d: -f2-)"
"$T24_CORT" measure cron --install --command-prefix "$T24_CORT" >/dev/null
assert_contains "$CORT_CRONTAB_FILE" "measure record" "the entry is installed before the uninstall"
bash "$INSTALL_SH" --uninstall > /tmp/smoke24.log 2>&1 || true
if cmp -s "$T24_ORIG" "$CORT_CRONTAB_FILE"; then
  pass "uninstall leaves the crontab byte-identical to its original"
else
  fail "uninstall did not restore the crontab (see /tmp/smoke24.log)"
fi
rm -f "$T24_ORIG"
unset T24_CORT T24_ORIG

# ── summary ──────────────────────────────────────────────────────
echo ""
echo "=== smoke results: $PASS passed, $FAIL failed ==="
# Cleanup
rm -rf "$TMPHOME" "$CORT_CRONTAB_FILE"
if [ "$FAIL" -gt 0 ]; then exit 1; fi
