#!/usr/bin/env bash
#
# golden-dogfood.sh — the machine-checkable half of repobox's golden-dogfood
# acceptance gate.
#
# The locked goal this gate exists to prove:
#
#   "A fresh agent with zero prior context, given only the repo's own docs,
#    takes a platform worktree from cold checkout to a booted, reachable,
#    observable, disposable stack with one command — and every single claim the
#    tooling makes along the way is true."
#
# `docs/golden-dogfood.md` is the runbook: it carries the item table, the
# contracted citation behind every assertion here, and the COLD-AGENT PROTOCOL
# for item 1's other half (a fresh zero-context agent, which is a protocol an
# orchestrator runs, not something a script can fake).
#
# What this script does NOT prove, stated up front so nobody reads more into a
# green run than it earns:
#   * It is not the cold agent. It runs the documented commands itself, so it
#     proves the commands are true, not that the docs lead an agent to them.
#   * It does not re-execute every block of the consuming repo's §3 (item 7);
#     it runs the adoption-standard smoke, the pin identity check, and §3's
#     designated first command. The rest is the runbook's human/agent half.
#   * A SKIP is never a PASS. Every feature this binary does not have is
#     reported as SKIPPED with the error code or probe that proved its absence.
#
# Secret discipline, absolute:
#   * No credential value is ever printed, captured, or written. Environment
#     variable NAMES only.
#   * The console transcript carries verdict/check/metric/note lines only, with
#     URLs masked. Full command output goes to the results directory on local
#     disk, and the leak scanner runs over exactly that directory at the end.
#   * A non-zero credential-shaped-string count fails the whole run.

set -euo pipefail

# ---------------------------------------------------------------------------
# Constants and defaults
# ---------------------------------------------------------------------------

SCRIPT_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPOBOX_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

# The warm command-to-ready threshold from the goal statement. Configurable
# because a cold image bake is a different animal: ADR 0001 §5 budgets 45
# minutes for one, and `REPOBOX_HOSTED_READY_TIMEOUT_SECONDS` is what moves the
# binary's own gate.
READY_BUDGET_SECONDS_DEFAULT=300

# How long item 5 may wait for `stack status` to report the killed sandbox as
# exited. One hosted status is a bounded read — at worst one 10s HTTP request
# timeout plus one 15s liveness poll (docs/agent-contract.md, "Hosted stacks on
# the read surfaces") — so this budget is several such reads, not an open wait.
EXITED_BUDGET_SECONDS_DEFAULT=120

# How long item 2 follows the supervisor log before interrupting it. `--follow`
# has no call deadline by contract, so the interrupt is ours to send.
FOLLOW_SECONDS_DEFAULT=25

# `stack prune` requires `--older-than` whatever the hosted half does with it,
# and the two halves read it differently. `stack prune --help` states the hosted
# rule: "Each record's own expiry decides — `expires_at`, or `launched_at +
# ttl_seconds` when that cannot be read; `--older-than` is the floor only for
# records naming no expiry at all". The record this gate plants carries an
# `expires_at`, so *any* `--older-than` reaps it identically.
#
# The Xata half reads the same flag as a real age threshold over remote branches
# on the configured target — branches this run never created. `0h` is therefore
# the single most destructive value available and buys the hosted half nothing.
# One year is far past any live sandbox branch, so the Xata half selects nothing
# while the hosted half behaves exactly as it would at `0h`. The blast-radius
# guard in `phase_6_reap` is the belt to this braces.
PRUNE_OLDER_THAN_DEFAULT=8760h

# Defaults that the CLI overrides.
ENV_PREFIX=""
RESULTS_DIR=""
BINARY=""
PHASE_SELECTOR="all"
DRY_RUN=0
SELF_TEST=0
READY_BUDGET_SECONDS=$READY_BUDGET_SECONDS_DEFAULT
EXITED_BUDGET_SECONDS=$EXITED_BUDGET_SECONDS_DEFAULT
FOLLOW_SECONDS=$FOLLOW_SECONDS_DEFAULT
PRUNE_OLDER_THAN=$PRUNE_OLDER_THAN_DEFAULT
STATE_ROOT="${XDG_STATE_HOME:-$HOME/.local/state}/repobox"
ADOPTION_DOC=""
AUTH_MODE=auto
AUTH_LOGIN_PATH=/api/dev/login
# The certified callers' query string, verbatim: platform
# `scripts/certify-stack.sh` signs in with
# `curl -c jar -b jar -L ".../api/dev/login?persona=default&to=/tickets"`. The
# route reads both parameters, and `to` is where the redirect that sets the
# cookie points.
AUTH_LOGIN_QUERY='persona=default&to=/tickets'
# The cookie the sign-in must set, in the certified sandbox posture
# (`NEURA_SANDBOX_E2E_AUTH=1`) and in the non-E2E posture the runbook also
# describes. Either name proves a sign-in happened; the evidence says which one
# was found, because they mean different postures.
AUTH_SESSION_COOKIES='neura-sandbox-session wos-session'
# The frontend's own port inside the sandbox, which is where the sign-in goes.
#
# The certified supervisor starts Next with `next start -p 3517 --hostname
# 127.0.0.1` and exports no port variable — 3517 is written into
# `modal_neura_start.sh` in nine places — and both certified callers default
# to that same port through an override of their own:
# `${CERTIFY_FE_PORT:-3517}` in certify-stack.sh, `${SMOKE_FE_PORT:-3517}` in
# branch_smoke.sh. This mirrors them: 3517 by default, and `FE_PORT` honoured
# inside the sandbox if the supervisor ever starts exporting one.
#
# `--auth-frontend-port` beats both. An operator reaching for the flag is
# correcting something, and a sandbox value that is stale or malformed is
# exactly what they would be correcting — so the flag wins, and a `FE_PORT`
# that is not a TCP port is ignored rather than sent, since the gate validates
# its own flag and would otherwise trust the sandbox's more than the operator's.
AUTH_FRONTEND_PORT=3517
# Whether `--auth-frontend-port` was given. An explicit operator override beats
# whatever the sandbox says, which is the same precedence repobox's own resolver
# uses: flag, then environment, then a derived default.
AUTH_FRONTEND_PORT_EXPLICIT=0
AUTH_DATA_PATH=/api/work-items
AUTH_EXPECT_SOURCE=pepper
LAUNCH_IF_NEEDED=0
REQUIRE_PASS=0
WORKTREES=()

usage() {
  cat <<'USAGE'
golden-dogfood.sh — machine-checkable phases of the repobox golden-dogfood gate

USAGE:
  scripts/golden-dogfood.sh [OPTIONS] PRIMARY_WORKTREE [EXTRA_WORKTREE ...]
  scripts/golden-dogfood.sh --self-test

ARGUMENTS:
  PRIMARY_WORKTREE   Absolute path to a platform worktree carrying
                     repobox.workspace.yml. Items 1, 2, 3 and 5 run here.
  EXTRA_WORKTREE     Additional distinct worktrees. Item 4 needs at least two
                     of them (three concurrent stacks including the primary);
                     with fewer, item 4 is SKIPPED, never PASSED.

OPTIONS:
  --env-prefix NAME          Environment-name prefix for every stack this gate
                             creates. Required unless --self-test.
                             Shape: ^[a-z0-9][a-z0-9-]{1,30}$
  --results-dir DIR          Where captured output and verdicts are written.
                             Default: ./golden-dogfood-<utc timestamp>
  --binary PATH              repobox binary under test.
                             Default: $CARGO_TARGET_DIR/debug/repobox, else
                             <repo>/target/debug/repobox.
  --phase SELECTOR           all (default), or a comma-separated list of item
                             numbers 1-8, or their names:
                             boot,observe,exec,concurrency,failure,disposal,
                             docs,selftest. `all` composes: `--phase all,7` is
                             the same set as `--phase all`.
  --dry-run                  Validate arguments, preflights and per-phase
                             preconditions, print the plan, execute no phase.
  --self-test                Offline self-test: leak-scanner fixtures, verdict
                             line format, and the --dry-run path against a
                             synthetic fixture worktree. No network, no Modal.
  --ready-budget-seconds N   Warm command-to-ready threshold (default 300).
  --exited-budget-seconds N  Item 5 flip-to-exited budget (default 120).
  --follow-seconds N         Item 2 log-follow window (default 25).
  --prune-older-than DUR     --older-than passed to stack prune (default 8760h).
                             The hosted reap honours each record's own expiry,
                             so this only moves the Xata half's blast radius.
  --state-root DIR           repobox XDG state root (default
                             ${XDG_STATE_HOME:-$HOME/.local/state}/repobox).
  --adoption-doc PATH        Item 7's adoption doc, relative to the primary
                             worktree or absolute. Default: first match of
                             TESTING-WITH-REPOBOX.md, docs/how-to/testing-with-repobox.md.
  --auth-mode MODE           auto|host|sandbox|off for item 2's authed leg.
  --auth-login-path PATH     Default /api/dev/login
  --auth-data-path PATH      Default /api/work-items
  --auth-expect-source NAME  Default pepper
  --launch-if-needed         Let a phase that requires a live primary stack
                             launch one when run alone.
  --auth-frontend-port N     The frontend's own port inside the sandbox, where
                             the sign-in goes; nginx on 8080 sets
                             X-Forwarded-Proto https, which the route's loopback
                             bypass refuses (default 3517, as the certified
                             callers use).
  --require-pass             Treat a SKIPPED item as a failed run (exit 1). A
                             skip is an unproven claim, so an orchestrator that
                             wants "green means proven" passes this.
  -h, --help                 This text.

ENVIRONMENT (names only; this script never reads or prints a value):
  MODAL_TOKEN_ID, MODAL_TOKEN_SECRET   Modal control plane, host-side only.
  DEV_LOGIN_SECRET                     Optional; enables item 2's host-side
                                       authed leg without an in-sandbox exec.
  CARGO_TARGET_DIR                     Where --binary defaults look first.

OUTPUT:
  One verdict line per item, on stdout and in <results>/verdicts.txt:
    ITEM=<n> VERDICT=PASS|FAIL|SKIPPED EVIDENCE=<one line>
  Sub-checks:
    CHECK ITEM=<n> NAME=<slug> VERDICT=... EVIDENCE=<one line>
  Metrics:
    METRIC NAME=<slug> VALUE=<value>

EXIT CODES:
  0  every selected item PASSED — or was honestly SKIPPED, unless
     --require-pass is passed — and zero credential-shaped strings.
  1  at least one item FAILED, the leak scan found anything, or --require-pass
     was passed and at least one item was SKIPPED.
  2  usage error or a failed preflight.
  3  --self-test only: no check failed, but at least one leg did not run.

  A SKIPPED item is never a pass. Without --require-pass, exit 0 means "nothing
  this run measured was false", NOT "every claim was proven". The SUMMARY line
  carries SKIPPED=<n>; branch on that, or pass --require-pass.
USAGE
}

die() {
  printf 'golden-dogfood: %s\n' "$1" >&2
  exit "${2:-2}"
}

# ---------------------------------------------------------------------------
# Argument parsing
# ---------------------------------------------------------------------------

# A missing option value is a usage error, and this script documents usage
# errors as exit 2. `${2:?…}` raises the shell's own parameter-unset error and
# exits 1, which is the code reserved for "an item failed" — an orchestrator
# reading that as a failed gate rather than a typo is exactly the confusion the
# EXIT CODES block exists to prevent.
need_value() { # need_value <flag> <remaining argc>
  [ "$2" -ge 2 ] || die "$1 needs a value"
}

parse_args() {
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --env-prefix) need_value "$1" "$#"; ENV_PREFIX=$2; shift 2 ;;
      --env-prefix=*) ENV_PREFIX=${1#*=}; shift ;;
      --results-dir) need_value "$1" "$#"; RESULTS_DIR=$2; shift 2 ;;
      --results-dir=*) RESULTS_DIR=${1#*=}; shift ;;
      --binary) need_value "$1" "$#"; BINARY=$2; shift 2 ;;
      --binary=*) BINARY=${1#*=}; shift ;;
      --phase) need_value "$1" "$#"; PHASE_SELECTOR=$2; shift 2 ;;
      --phase=*) PHASE_SELECTOR=${1#*=}; shift ;;
      --dry-run) DRY_RUN=1; shift ;;
      --self-test) SELF_TEST=1; shift ;;
      --ready-budget-seconds) need_value "$1" "$#"; READY_BUDGET_SECONDS=$2; shift 2 ;;
      --ready-budget-seconds=*) READY_BUDGET_SECONDS=${1#*=}; shift ;;
      --exited-budget-seconds) need_value "$1" "$#"; EXITED_BUDGET_SECONDS=$2; shift 2 ;;
      --exited-budget-seconds=*) EXITED_BUDGET_SECONDS=${1#*=}; shift ;;
      --follow-seconds) need_value "$1" "$#"; FOLLOW_SECONDS=$2; shift 2 ;;
      --follow-seconds=*) FOLLOW_SECONDS=${1#*=}; shift ;;
      --prune-older-than) need_value "$1" "$#"; PRUNE_OLDER_THAN=$2; shift 2 ;;
      --prune-older-than=*) PRUNE_OLDER_THAN=${1#*=}; shift ;;
      --state-root) need_value "$1" "$#"; STATE_ROOT=$2; shift 2 ;;
      --state-root=*) STATE_ROOT=${1#*=}; shift ;;
      --adoption-doc) need_value "$1" "$#"; ADOPTION_DOC=$2; shift 2 ;;
      --adoption-doc=*) ADOPTION_DOC=${1#*=}; shift ;;
      --auth-mode) need_value "$1" "$#"; AUTH_MODE=$2; shift 2 ;;
      --auth-mode=*) AUTH_MODE=${1#*=}; shift ;;
      --auth-login-path) need_value "$1" "$#"; AUTH_LOGIN_PATH=$2; shift 2 ;;
      --auth-login-path=*) AUTH_LOGIN_PATH=${1#*=}; shift ;;
      --auth-data-path) need_value "$1" "$#"; AUTH_DATA_PATH=$2; shift 2 ;;
      --auth-data-path=*) AUTH_DATA_PATH=${1#*=}; shift ;;
      --auth-expect-source) need_value "$1" "$#"; AUTH_EXPECT_SOURCE=$2; shift 2 ;;
      --auth-expect-source=*) AUTH_EXPECT_SOURCE=${1#*=}; shift ;;
      --auth-frontend-port) need_value "$1" "$#"; AUTH_FRONTEND_PORT=$2; AUTH_FRONTEND_PORT_EXPLICIT=1; shift 2 ;;
      --auth-frontend-port=*) AUTH_FRONTEND_PORT=${1#*=}; AUTH_FRONTEND_PORT_EXPLICIT=1; shift ;;
      --launch-if-needed) LAUNCH_IF_NEEDED=1; shift ;;
      --require-pass) REQUIRE_PASS=1; shift ;;
      -h|--help) usage; exit 0 ;;
      --) shift; while [ "$#" -gt 0 ]; do WORKTREES+=("$1"); shift; done ;;
      -*) die "unknown option: $1" ;;
      *) WORKTREES+=("$1"); shift ;;
    esac
  done
}

# ---------------------------------------------------------------------------
# Reporting. The console transcript is the only thing that leaves this machine,
# so it carries verdicts, checks, metrics and notes — never child output, never
# a URL, never a value.
# ---------------------------------------------------------------------------

FAILED_ITEMS=0
SKIPPED_ITEMS=0
PASSED_ITEMS=0
INTERVENTIONS=0
LEAK_COUNT=-1
ENTROPY_COLLATERAL=0

# Feature detection results: unknown | present | absent. A SKIP is never a PASS,
# so anything that stays `absent` reports the probe that proved it.
FEATURE_HOSTED_EXEC=unknown
FEATURE_HOSTED_EXEC_WHY="not probed"
FEATURE_HOSTED_REAP=unknown
FEATURE_HOSTED_REAP_WHY="not probed"

# One line, no newlines, no tabs: the verdict grammar has to stay grep-able.
oneline() {
  printf '%s' "$1" | tr '\n\t' '  ' | sed 's/  */ /g; s/^ //; s/ $//'
}

emit() {
  printf '%s\n' "$1"
  if [ -n "${VERDICT_FILE:-}" ]; then
    printf '%s\n' "$1" >>"$VERDICT_FILE"
  fi
}

note() { emit "NOTE $(oneline "$1")"; }

check() { # check <item> <name> <verdict> <evidence>
  emit "CHECK ITEM=$1 NAME=$2 VERDICT=$3 EVIDENCE=$(oneline "$4")"
}

# A metric may carry a detail: the reason its value is not a measurement. The
# detail is a third tab-separated column in metrics.tsv and a `DETAIL=` suffix
# on the console line, so a reader that only knows the two-column form still
# reads name and value correctly.
metric() { # metric <name> <value> [detail]
  local line
  line="METRIC NAME=$1 VALUE=$(oneline "$2")"
  if [ -n "${3:-}" ]; then
    line="$line DETAIL=$(oneline "$3")"
  fi
  emit "$line"
  if [ -n "${METRIC_FILE:-}" ]; then
    if [ -n "${3:-}" ]; then
      printf '%s\t%s\t%s\n' "$1" "$(oneline "$2")" "$(oneline "$3")" >>"$METRIC_FILE"
    else
      printf '%s\t%s\n' "$1" "$(oneline "$2")" >>"$METRIC_FILE"
    fi
  fi
}

verdict() { # verdict <item> <verdict> <evidence>
  emit "ITEM=$1 VERDICT=$2 EVIDENCE=$(oneline "$3")"
  case "$2" in
    PASS) PASSED_ITEMS=$((PASSED_ITEMS + 1)) ;;
    FAIL) FAILED_ITEMS=$((FAILED_ITEMS + 1)) ;;
    SKIPPED) SKIPPED_ITEMS=$((SKIPPED_ITEMS + 1)) ;;
    *) die "internal: bad verdict '$2'" ;;
  esac
}

# Per-item sub-check accumulator. FAIL beats SKIPPED beats PASS, because a
# partially-skipped item has not proven its claim and must never read as one
# that has.
ITEM_STATE=PASS
ITEM_NOTES=""
item_begin() { ITEM_STATE=PASS; ITEM_NOTES=""; }
item_check() { # item_check <item> <name> <verdict> <evidence>
  check "$1" "$2" "$3" "$4"
  case "$3" in
    FAIL) ITEM_STATE=FAIL ;;
    SKIPPED) [ "$ITEM_STATE" = FAIL ] || ITEM_STATE=SKIPPED ;;
  esac
  if [ "$3" != PASS ]; then
    ITEM_NOTES="${ITEM_NOTES:+$ITEM_NOTES; }$2:$3 $(oneline "$4")"
  fi
}
item_end() { # item_end <item> <pass evidence>
  if [ "$ITEM_STATE" = PASS ]; then
    verdict "$1" PASS "$2"
  else
    verdict "$1" "$ITEM_STATE" "$ITEM_NOTES"
  fi
}

# A URL is not a secret, but a hosted tunnel is a publicly reachable
# unauthenticated environment and this transcript ships to telemetry. Evidence
# lines carry the shape, never the host.
mask_url() {
  printf '%s' "$1" | sed -E 's#^(https?://)[^/]*#\1[masked-host]#'
}

# ---------------------------------------------------------------------------
# Cleanup. Two stacks: run-scoped (the primary stack, drained when the script
# exits however it exits) and phase-scoped (everything a single phase creates,
# drained unconditionally when that phase ends). Nothing is ever cleaned by
# guessing a pathname — teardown is always by (worktree, environment) identity,
# and record files are only touched after their contents are matched.
# ---------------------------------------------------------------------------

RUN_CLEANUP=()
PHASE_CLEANUP=()

push_run_cleanup() { RUN_CLEANUP+=("$1"); }
push_phase_cleanup() { PHASE_CLEANUP+=("$1"); }

# Drop the most recently registered phase cleanup, for the case where the phase
# has just performed that teardown itself as the thing under test. Leaving it
# registered ran `stack down` twice on the happy path, and the second one errors
# against a real binary — which the teardown helper then reports as "needed
# --force", retries with `--force`, and possibly reports as "FAILED even with
# --force": three alarming NOTE lines describing a clean disposal.
pop_phase_cleanup() {
  local last=$(( ${#PHASE_CLEANUP[@]} - 1 ))
  if [ "$last" -ge 0 ]; then
    unset 'PHASE_CLEANUP[last]'
    PHASE_CLEANUP=("${PHASE_CLEANUP[@]}")
  fi
}

# Drop a registered run cleanup by its exact command, for the case where the
# phase that registered it has already run it — see `drain_primary_teardown`.
# This matches the command rather than popping the top of the stack, because
# anything may have registered in between and popping blind would disarm it.
forget_run_cleanup() { # forget_run_cleanup <command>
  local index kept=()
  for (( index=0; index < ${#RUN_CLEANUP[@]}; index++ )); do
    if [ "${RUN_CLEANUP[$index]}" != "$1" ]; then
      kept+=("${RUN_CLEANUP[$index]}")
    fi
  done
  if [ "${#kept[@]}" -gt 0 ]; then
    RUN_CLEANUP=("${kept[@]}")
  else
    RUN_CLEANUP=()
  fi
}

drain_phase_cleanup() {
  local index
  for (( index=${#PHASE_CLEANUP[@]} - 1; index >= 0; index-- )); do
    eval "${PHASE_CLEANUP[$index]}" || note "phase cleanup step failed: ${PHASE_CLEANUP[$index]}"
  done
  PHASE_CLEANUP=()
}

drain_run_cleanup() {
  local index
  drain_phase_cleanup
  for (( index=${#RUN_CLEANUP[@]} - 1; index >= 0; index-- )); do
    eval "${RUN_CLEANUP[$index]}" || note "run cleanup step failed: ${RUN_CLEANUP[$index]}"
  done
  RUN_CLEANUP=()
}

on_exit() {
  local status=$?
  trap - EXIT INT TERM HUP
  drain_run_cleanup
  exit "$status"
}
trap on_exit EXIT INT TERM HUP

# ---------------------------------------------------------------------------
# Command execution. Every child gets stdin from /dev/null: this gate is
# unattended by construction, and a command that would have prompted is an
# intervention, which the goal statement says must be zero.
# ---------------------------------------------------------------------------

LAST_EXIT=0
LAST_STDOUT=""
LAST_STDERR=""

run_capture() { # run_capture <slug> <argv...>
  local slug=$1; shift
  local dir="$RESULTS_DIR/capture"
  mkdir -p "$dir"
  LAST_STDOUT="$dir/$slug.stdout"
  LAST_STDERR="$dir/$slug.stderr"
  printf '%s\n' "$*" >"$dir/$slug.argv"
  set +e
  "$@" >"$LAST_STDOUT" 2>"$LAST_STDERR" </dev/null
  LAST_EXIT=$?
  set -e
  printf '%s\n' "$LAST_EXIT" >"$dir/$slug.exit"
  count_interventions "$LAST_STDERR"
  return 0
}

# An intervention is a place the tooling stopped and asked a human. Two error
# codes mean exactly that, and both are contracted: `confirmation_required`
# (docs/agent-contract.md, JSON error shape) and the `auth_pending` event
# (agent-contract.md, Authentication). The item 5 fault injection is deliberate
# and scripted, so it is not one.
count_interventions() {
  local file=$1 hits
  [ -f "$file" ] || return 0
  hits=$(grep -c -e 'confirmation_required' -e 'auth_pending' "$file" 2>/dev/null || true)
  [ -n "$hits" ] || hits=0
  if [ "$hits" -gt 0 ]; then
    INTERVENTIONS=$((INTERVENTIONS + hits))
  fi
}

# Deliberately not named `repobox`: a shell function by that name shadows the
# binary for `command -v`, and resolve_binary would then "find" itself.
run_repobox() { # run_repobox <slug> <args...>
  local slug=$1; shift
  run_capture "$slug" env REPOBOX_NO_UPDATE_CHECK=1 "$BINARY" "$@"
}

# One extra environment variable for a single child. The assignment is recorded
# in that capture's `.argv` like every other argument, so this is for naming
# things — an environment — never for passing a value that must not be written
# down.
run_repobox_env() { # run_repobox_env <NAME=value> <slug> <args...>
  local assignment=$1 slug=$2; shift 2
  run_capture "$slug" env REPOBOX_NO_UPDATE_CHECK=1 "$assignment" "$BINARY" "$@"
}

# The last parsable JSON error code in a captured stderr. repobox writes
# diagnostics to stderr alongside the JSON envelope, so this scans rather than
# assuming the whole file is JSON.
json_error_code() {
  local file=$1 line code last=""
  [ -f "$file" ] || return 0
  while IFS= read -r line; do
    code=$(printf '%s' "$line" | jq -r '.error.code // empty' 2>/dev/null || true)
    [ -n "$code" ] && last=$code
  done <"$file"
  if [ -z "$last" ]; then
    # Nothing parsed a line at a time, so try the whole capture as a stream of
    # JSON values: an envelope pretty-printed across several lines is invisible
    # to the scan above, exactly as it was to `json_last_data`.
    last=$(jq -s -r '[.[] | select(type == "object") | .error.code? // empty]
                     | if length == 0 then empty else .[-1] end' <"$file" 2>/dev/null || true)
  fi
  printf '%s' "$last"
}

# The last `data` payload in a captured stdout, as compact JSON. A stream ends
# with its `result` event; a one-shot is a single envelope.
#
# The capture is parsed as a *stream of JSON values*, not line by line. Both
# shapes reach this helper and only one of them is JSONL: `stack up` streams one
# object per line, while the one-shot reads — `stack status`, `stack list`,
# `stack url` — pretty-print a single envelope across many lines. A line-by-line
# reader extracts nothing at all from those, and every field downstream then
# reads `absent`: that is what manufactured item 2's `status_health_state`, all
# three of item 5's failures and item 4's `no_crosstalk` in the 2026-09-06 run B,
# against a stack that was in fact healthy. jq's own parser reads a concatenated
# stream of values, so it reads both shapes identically.
json_last_data() {
  local file=$1 line parsed last=""
  [ -f "$file" ] || return 0
  last=$(jq -s -c '[.[] | select(type == "object" and has("data"))]
                   | if length == 0 then empty else .[-1].data end' <"$file" 2>/dev/null || true)
  if [ -n "$last" ]; then
    printf '%s' "$last"
    return 0
  fi
  # Salvage: a capture that is not a clean stream of JSON values — a diagnostic
  # line wedged into stdout, a truncated tail — still yields whatever whole
  # lines can be parsed on their own, which is what this helper used to do for
  # every capture.
  while IFS= read -r line; do
    parsed=$(printf '%s' "$line" | jq -c 'select(has("data")) | .data' 2>/dev/null || true)
    [ -n "$parsed" ] && last=$parsed
  done <"$file"
  printf '%s' "$last"
}

# Does a JSONL capture contain an event with this name?
has_event() { # has_event <file> <event>
  [ -f "$1" ] || return 1
  jq -e --arg event "$2" 'select(.event == $event)' <"$1" >/dev/null 2>&1
}

# First value of a jq filter across a JSONL capture.
event_field() { # event_field <file> <event> <jq filter over .data>
  [ -f "$1" ] || return 0
  jq -r --arg event "$2" "select(.event == \$event) | .data | $3 // empty" <"$1" 2>/dev/null | head -1
}

# ---------------------------------------------------------------------------
# Small helpers
# ---------------------------------------------------------------------------

now_seconds() { date -u +%s; }
utc_stamp() { date -u +%Y%m%dT%H%M%SZ; }

require_tool() {
  command -v "$1" >/dev/null 2>&1 || die "required tool not on PATH: $1"
}

# Mirrors `repobox_runtime_modal::record::host_id` — sha256 of the trimmed
# /etc/machine-id (else $HOSTNAME), first 16 bytes hex.
compute_host_id() {
  local raw=""
  if [ -r /etc/machine-id ]; then
    raw=$(tr -d '[:space:]' </etc/machine-id)
  fi
  if [ -z "$raw" ]; then
    raw=${HOSTNAME:-unknown-host}
  fi
  printf '%s' "$raw" | sha256sum | cut -c1-32
}

# A canary presence check, never a length check: exit code, non-empty, no
# ESC/ANSI bytes. An expired credential helper prints a TUI and exits 0, so a
# byte count reads chrome as a present secret. The value is discarded here and
# never leaves this function.
env_present() { # env_present <NAME>
  local name=$1 value
  value=${!name-}
  [ -n "$value" ] || return 1
  case "$value" in
    *$'\033'*) return 1 ;;
  esac
  return 0
}

phase_selected() { # phase_selected <n>
  case ",$PHASES," in
    *",$1,"*) return 0 ;;
  esac
  return 1
}

# ---------------------------------------------------------------------------
# Leak scan
#
# The shapes are the ones repobox's own unified redactor documents in
# crates/repobox-runtime-modal/src/sidecar.rs — provider token prefixes, JWTs,
# NAME=value for secret-shaped names, presigned-URL signature parameters, the
# value after a credential header, database and userinfo-bearing URLs, the
# `rbx`-prefixed object-store key the launcher mints, and bare high-entropy
# values.
#
# The divergences from that redactor are enumerated in docs/golden-dogfood.md
# under "Where this scanner and the redactor differ" — deliberate ones and
# known gaps both, because a list that claims to be exhaustive and is not is
# worse than no list. The two deliberate ones:
#
#  1. A bare *mention* of a denied name (MODAL_TOKEN…, INFISICAL_…, XATA_…,
#     RAILWAY_…, dev_login) is not a finding here. The redactor drops such a
#     line whole because a sandbox has no reason to name them at all; this
#     gate's own transcript names them by design, as environment variable
#     names. Only an assignment with a value is a finding, and a shell
#     parameter expansion is a mention *when it carries no value*. The
#     distinction is the operator, not the braces:
#
#       excluded, value-free   ${NAME}  ${NAME:-}  ${NAME:?why}  ${NAME:+y}
#                              ${NAME:0:4}  ${NAME#trim}  ${NAME/a/b}
#       a finding, value-bearing  ${NAME=lit}  ${NAME:=lit}  ${NAME:-lit}
#
#     `${NAME:=lit}` assigns that literal to the name and `${NAME:-lit}` puts
#     it in the text; either beside a denied name is exactly what this rule is
#     for, so excluding every `${NAME…}` would have been a hole rather than a
#     fix. Outside braces the rules require the character before the name to be
#     neither `{` nor a name character, which is what stops a match sliding
#     into the middle of a name to dodge the exclusion, and `NAME=value`,
#     ` NAME=value` and `"NAME": "value"` all still match.
#
#     No shape of real value is excluded: the value class stays
#     `[^[:space:]"']`, so `NAME=:short` and `NAME=-dash` still fire. Run F
#     reported a leak against `if [ -n "${DEV_LOGIN_SECRET:-}" ]; then` — a bare
#     name, no value — which is exactly what this list promises is not a
#     finding (#281). The fixture written for it then caught
#     `denied_name_assignment` doing the same thing, so both rules carry it.
#  2. The entropy rule's documented collateral — a 32/40/64 character hex-only
#     value, i.e. an md5/git-object/sha256 digest — is counted as collateral,
#     not as a leak. The launcher's own generated credentials are 48 hex
#     characters (`random_token(24)`), so they stay on the leak side of that
#     line. The cost, stated: a hypothetical secret that happened to be exactly
#     32, 40 or 64 hex characters would be missed here.
#
# The report records rule, file and line number. It never records the matched
# text, because a leak report that quotes the leak is a second leak.
#
# Header-introduced rules require a *value*, not merely a non-space character.
# `Cookie:` followed by the English word "header" is prose about a cookie, and
# a scanner that fails the run on it is a scanner an operator learns to ignore
# — which is how the finding that mattered gets waved through. Twelve
# credential-class characters is the floor; the cost is that a genuinely tiny
# header credential is missed, and that is written down rather than pretended
# away.
# ---------------------------------------------------------------------------

# Introducer names, matched with `-`/`_` optional the way the redactor
# normalizes them, so `X-Api-Key:` on the wire, `"api_key":` in a JSON dump and
# `apikey:` in a MinIO banner are one name. Mirrors CREDENTIAL_INTRODUCERS in
# crates/repobox-runtime-modal/src/sidecar.rs.
LEAK_INTRODUCERS='([Pp]roxy[-_]?)?[Aa]uthorization|([Ss]et[-_]?)?[Cc]ookie|[Xx][-_]?[Aa]pi[-_]?[Kk]ey|[Aa]pi[-_]?[Kk]ey|[Xx][-_]?[Aa]uth[-_]?[Tt]oken|[Xx][-_]?[Dd]ev[-_]?[Ll]ogin[-_]?[Ss]ecret|[Aa]ccess[-_]?[Kk]ey|[Ss]ecret[-_]?[Kk]ey|[Rr]oot[Pp]ass|[Pp]ass(word|wd)'

leak_rule_regexes() {
  cat <<REGEX
dsn_password|(postgres|postgresql|mysql|mongodb|redis|amqp)://[^:@/[:space:]]+:[^@/[:space:]]+@
encoded_dsn_password|(postgres|postgresql|mysql|mongodb|redis|amqp)%3[Aa]%2[Ff]%2[Ff][^[:space:]]*%3[Aa][^[:space:]]*%40
url_userinfo|https?://[^:@/[:space:]]+:[^@/[:space:]]+@
provider_token|\\b(ak-|as-|sk-|sk_|rk_|npm_|glpat-|ghp[_-]|gho[_-]|ghs[_-]|dop_v1_|github_pat_)[A-Za-z0-9_-]{8,}
slack_token|(xoxb-|xoxp-)[A-Za-z0-9-]{10,}
aws_access_key|(AKIA|ASIA)[0-9A-Z]{16}
jwt|eyJ[A-Za-z0-9_-]{8,}\\.[A-Za-z0-9_-]{8,}\\.
query_credential|[?&](secret|token|api_key|apikey|password|sig|signature|X-Amz-Signature|X-Amz-Credential)=[^&[:space:]"']+
credential_header|($LEAK_INTRODUCERS)["']?[[:space:]]*[:=][[:space:]]*["']?([Bb]earer|[Bb]asic|[Tt]oken|[Dd]igest)?[[:space:]]*[A-Za-z0-9+/=_.~-]{12,}
secret_assignment|((^|[^{A-Z0-9_])[A-Z0-9_]*(SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|APIKEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIAL|DATABASE_URL)[A-Z0-9_]*["']?[[:space:]]*[=:][[:space:]]*('[^[:space:]']|["]?([^[:space:]"'$]|[$][0-9]+[A-Za-z]))|[{][A-Z0-9_]*(SECRET|TOKEN|PASSWORD|PASSWD|API_KEY|APIKEY|ACCESS_KEY|PRIVATE_KEY|CREDENTIAL|DATABASE_URL)[A-Z0-9_]*(=|:=|:-)('[^[:space:]'}]|["]?([^[:space:]"'}$]|[$][0-9]+[A-Za-z])))
denied_name_assignment|((^|[^{A-Z0-9_])(MODAL_TOKEN[A-Z_]*|INFISICAL_[A-Z_]+|XATA_[A-Z_]+|RAILWAY_[A-Z_]+)["']?[[:space:]]*[=:][[:space:]]*('[^[:space:]']|["]?([^[:space:]"'$]|[$][0-9]+[A-Za-z]))|[{](MODAL_TOKEN[A-Z_]*|INFISICAL_[A-Z_]+|XATA_[A-Z_]+|RAILWAY_[A-Z_]+)(=|:=|:-)('[^[:space:]'}]|["]?([^[:space:]"'}$]|[$][0-9]+[A-Za-z])))
dev_login_url|dev_login_url["'[:space:]:=]+[^[:space:]]
minted_object_store_key|\\brbx[0-9a-f]{12,}\\b
REGEX
}

# A redaction marker is the redactor working, not a leak — but it is evidence
# about the *substring it replaced*, not about the rest of the line. Dropping
# the whole line meant a live DSN went unreported because the redactor had
# fired on a bearer token earlier on the same line, which is precisely the
# stream this gate audits. So the markers are erased from the line and the rule
# is re-applied to what is left: a match that survives is a match the redactor
# did not make.
LEAK_MARKER_STRIP='\[redacted[^]]*\]|\[masked-host\]|\*{4,}'

# Match a rule against one file, erasing redaction markers first. `grep -En`
# runs per file rather than recursively so the only text prefixed to the line
# is a line number, which no rule can match — a recursive scan puts the *path*
# in front of the content, and re-matching after the strip would then let a
# directory name manufacture a finding.
leak_scan_file() { # leak_scan_file <rule> <regex> <file>
  grep -En --binary-files=text -e "$2" "$3" 2>/dev/null |
    sed -E "s@$LEAK_MARKER_STRIP@ @g" |
    grep -E -e "$2" |
    cut -d: -f1 |
    sed "s#^#RULE=$1 FILE=$3:#" || true
}

leak_scan() { # leak_scan <dir> <report>
  local dir=$1 report=$2 rule regex hits total=0 candidates file collateral_file
  : >"$report"
  while IFS='|' read -r rule regex; do
    [ -n "$rule" ] || continue
    candidates=$(grep -REl --binary-files=text -e "$regex" "$dir" 2>/dev/null || true)
    [ -n "$candidates" ] || continue
    while IFS= read -r file; do
      [ -n "$file" ] || continue
      # The report lives inside the directory being scanned. It quotes no
      # match, so it can hold no leak — but a rule that matched its own
      # `RULE=… FILE=…` line would make the count grow with every rule.
      [ "$file" != "$report" ] || continue
      hits=$(leak_scan_file "$rule" "$regex" "$file")
      if [ -n "$hits" ]; then
        printf '%s\n' "$hits" >>"$report"
        total=$((total + $(printf '%s\n' "$hits" | grep -c . || true)))
      fi
    done <<EOF
$candidates
EOF
  done <<EOF
$(leak_rule_regexes)
EOF

  # The entropy rule needs more than a regex: 32+ alphanumeric with both a
  # digit and a letter, minus the hex-digest collateral the redactor's own
  # documentation names, minus the two shapes a Next.js-behind-nginx sandbox
  # emits by the hundred — a subresource-integrity digest and a content-hashed
  # asset filename. Both are counted as collateral, not waved away: an operator
  # who wants to know how much this rule is swallowing reads the metric.
  #
  # Written to a `mktemp` file, never to the results directory's parent: that
  # parent is not ours, may not be writable, and a second concurrent run would
  # race the same name.
  local entropy
  collateral_file=$(mktemp)
  # shellcheck disable=SC2016 # the awk program is deliberately unexpanded
  entropy=$(find "$dir" -type f ! -path "$report" -print0 2>/dev/null |
    xargs -0 --no-run-if-empty awk '
    {
      n = split($0, tok, /[^A-Za-z0-9]+/)
      for (i = 1; i <= n; i++) {
        t = tok[i]
        if (length(t) < 32) continue
        if (t !~ /[0-9]/) continue
        if (t !~ /[A-Za-z]/) continue
        if ((length(t) == 32 || length(t) == 40 || length(t) == 64) &&
            (t ~ /^[0-9a-f]+$/ || t ~ /^[0-9A-F]+$/)) { collateral++; continue }
        p = index($0, t)
        before = substr($0, 1, p - 1)
        after = substr($0, p + length(t))
        # A subresource-integrity value: `integrity sha512-<base64>`, whose
        # base64 the tokenizer has already chopped at every + and /.
        if (before ~ /(sha512|sha384|sha256|sha1|md5)-[A-Za-z0-9+\/=]*$/) { collateral++; continue }
        if (before ~ /integrity[":=[:space:]]+[A-Za-z0-9+\/=-]*$/) { collateral++; continue }
        # A content-hashed asset filename: `main.<hash>.js`.
        if (after ~ /^\.(js|mjs|cjs|css|map|woff2?|png|svg|ico)([^A-Za-z0-9]|$)/) { collateral++; continue }
        print "RULE=high_entropy FILE=" FILENAME ":" FNR
      }
    }
    END { print "COLLATERAL=" collateral + 0 > "/dev/stderr" }
  ' 2>"$collateral_file" || true)
  if [ -n "$entropy" ]; then
    printf '%s\n' "$entropy" >>"$report"
    total=$((total + $(printf '%s\n' "$entropy" | grep -c . || true)))
  fi
  ENTROPY_COLLATERAL=$(sed -n 's/^COLLATERAL=//p' "$collateral_file" 2>/dev/null |
    awk '{ sum += $1 } END { print sum + 0 }')
  rm -f "$collateral_file"
  LEAK_COUNT=$total
}

# ---------------------------------------------------------------------------
# Phase selection
# ---------------------------------------------------------------------------

normalize_phases() {
  local raw=$1 out="" token
  raw=${raw//[[:space:]]/}
  while [ -n "$raw" ]; do
    token=${raw%%,*}
    if [ "$token" = "$raw" ]; then raw=""; else raw=${raw#*,}; fi
    [ -n "$token" ] || continue
    # `all` composes with the numeric list rather than excluding it: a caller
    # who writes `--phase all,7` means "all of them", and rejecting that as an
    # unknown token teaches nothing.
    if [ "$token" = all ]; then
      for token in 1 2 3 4 5 6 7 8; do
        case ",$out," in
          *",$token,"*) ;;
          *) out="${out:+$out,}$token" ;;
        esac
      done
      continue
    fi
    case "$token" in
      1|boot) token=1 ;;
      2|observe|observability) token=2 ;;
      3|exec) token=3 ;;
      4|concurrency|concurrent) token=4 ;;
      5|failure|honesty) token=5 ;;
      6|disposal|dispose|reap) token=6 ;;
      7|docs|doc) token=7 ;;
      8|selftest|self-test|gate) token=8 ;;
      *) die "unknown --phase token: $token" ;;
    esac
    case ",$out," in
      *",$token,"*) ;;
      *) out="${out:+$out,}$token" ;;
    esac
  done
  [ -n "$out" ] || die "--phase selected nothing"
  # Ascending, so `run.tsv` records the same string however the caller spelled
  # the selector.
  PHASES=$(printf '%s' "$out" | tr ',' '\n' | sort -n | tr '\n' ',' | sed 's/,$//')
}

# ---------------------------------------------------------------------------
# Preflight
# ---------------------------------------------------------------------------

PRIMARY_WORKTREE=""
BINARY_SHA=""
PIN_SHA=""

resolve_binary() {
  if [ -z "$BINARY" ]; then
    if [ -n "${CARGO_TARGET_DIR:-}" ] && [ -x "$CARGO_TARGET_DIR/debug/repobox" ]; then
      BINARY="$CARGO_TARGET_DIR/debug/repobox"
    elif [ -x "$REPOBOX_ROOT/target/debug/repobox" ]; then
      BINARY="$REPOBOX_ROOT/target/debug/repobox"
    elif [ -n "$(type -P repobox)" ]; then
      BINARY=$(type -P repobox)
    else
      die "no repobox binary: pass --binary PATH, or build one at \$CARGO_TARGET_DIR/debug/repobox"
    fi
  fi
  # `-x` alone accepts a directory, and every directory a user can enter is
  # executable. The failure then surfaces three checks later as "/tmp has no
  # 'stack' subcommand — this is a pre-0.2 binary", which sends the reader
  # looking for the wrong thing entirely.
  [ -f "$BINARY" ] || die "not a file: $BINARY"
  [ -x "$BINARY" ] || die "not executable: $BINARY"
  case "$BINARY" in
    /*) ;;
    *) BINARY=$(cd "$(dirname "$BINARY")" && pwd)/$(basename "$BINARY") ;;
  esac
  # The adoption standard's first rationalization: a stale 0.1.0 on PATH
  # predates `stack` and answers `unrecognized subcommand 'stack'`. Fail here
  # rather than let six items measure the wrong binary.
  if ! "$BINARY" stack --help >/dev/null 2>&1 </dev/null; then
    die "$BINARY has no 'stack' subcommand — this is a pre-0.2 binary. Build or install the pinned ref and pass --binary PATH."
  fi
}

# Arguments are validated before the binary is resolved: an argument error must
# be an argument error, not a report about the binary that would have run.
preflight_common() {
  require_tool jq
  require_tool grep
  require_tool awk
  require_tool sed
  require_tool find
  require_tool sha256sum

  [ "${#WORKTREES[@]}" -ge 1 ] || die "a primary platform worktree path is required"
  local worktree canonical seen="" index=0
  for worktree in "${WORKTREES[@]}"; do
    case "$worktree" in
      /*) ;;
      *) die "worktree paths must be absolute: $worktree" ;;
    esac
    [ -d "$worktree" ] || die "not a directory: $worktree"
    [ -f "$worktree/repobox.workspace.yml" ] ||
      die "no repobox.workspace.yml in $worktree (stack commands would answer workspace_manifest_not_found, exit 3)"
    # Item 4's whole claim is "distinct checkouts", and `/w`, `/w/` and `/w/.`
    # are one checkout spelled three ways. Deduplicating on the literal string
    # let three spellings of one worktree report three concurrent stacks — and
    # then diagnose the contract's own per-worktree `hosted_checkout_lock_held`
    # refusal, which is correct behaviour, as a defect.
    canonical=$(cd "$worktree" && pwd -P) || die "cannot resolve worktree path: $worktree"
    case "|$seen|" in
      *"|$canonical|"*) die "duplicate worktree path: $worktree resolves to $canonical — item 4 needs distinct checkouts" ;;
    esac
    seen="$seen|$canonical"
    WORKTREES[index]=$canonical
    index=$((index + 1))
  done
  PRIMARY_WORKTREE=${WORKTREES[0]}

  [ -n "$ENV_PREFIX" ] || die "--env-prefix is required"
  printf '%s' "$ENV_PREFIX" | grep -Eq '^[a-z0-9][a-z0-9-]{1,30}$' ||
    die "--env-prefix must match ^[a-z0-9][a-z0-9-]{1,30}\$ (got: $ENV_PREFIX)"
  case "$ENV_PREFIX" in
    main|preprod|prod|production)
      die "--env-prefix names a base environment; repobox refuses those with base_environment_attach_only (exit 5)" ;;
  esac

  local number
  for number in "$READY_BUDGET_SECONDS" "$EXITED_BUDGET_SECONDS" "$FOLLOW_SECONDS"; do
    printf '%s' "$number" | grep -Eq '^[0-9]+$' || die "budget values must be whole seconds (got: $number)"
  done
  printf '%s' "$PRUNE_OLDER_THAN" | grep -Eq '^[0-9]+[smhd]$' ||
    die "--prune-older-than must be a duration like 0h or 168h (got: $PRUNE_OLDER_THAN)"

  case "$AUTH_MODE" in
    auto|host|sandbox|off) ;;
    *) die "--auth-mode must be auto, host, sandbox or off" ;;
  esac

  if ! printf '%s' "$AUTH_FRONTEND_PORT" | grep -Eq '^[0-9]{1,5}$' ||
    [ "$AUTH_FRONTEND_PORT" -lt 1 ] || [ "$AUTH_FRONTEND_PORT" -gt 65535 ]; then
    die "--auth-frontend-port must be a TCP port between 1 and 65535 (got: $AUTH_FRONTEND_PORT)"
  fi

  if [ -z "$RESULTS_DIR" ]; then
    RESULTS_DIR="$PWD/golden-dogfood-$(utc_stamp)"
  fi
  case "$RESULTS_DIR" in
    /*) ;;
    *) RESULTS_DIR="$PWD/$RESULTS_DIR" ;;
  esac

  resolve_binary
}

# The binary's identity against the consuming repo's committed pin. `--version`
# embeds the 12-character compile-time SHA (crates/repobox/build.rs), and
# `.repobox-pin` is 40 characters, so the comparison is on the prefix.
read_identity() {
  local version_json
  set +e
  version_json=$("$BINARY" --version --json </dev/null 2>/dev/null)
  set -e
  BINARY_SHA=$(printf '%s' "$version_json" | jq -r '.data.git_sha // empty' 2>/dev/null || true)
  if [ -f "$PRIMARY_WORKTREE/.repobox-pin" ]; then
    PIN_SHA=$(tr -d '[:space:]' <"$PRIMARY_WORKTREE/.repobox-pin")
  fi
}

# ---------------------------------------------------------------------------
# Feature detection. Item 3's in-sandbox exec (ADR 0001 PR7) and item 6's TTL
# reap (ADR 0001 §9, PR6) may not be in the binary under test. Probing is
# mandatory: reporting a missing feature as PASS would be exactly the class of
# untrue claim this gate exists to catch.
# ---------------------------------------------------------------------------

probe_hosted_reap() {
  local help
  set +e
  help=$("$BINARY" stack prune --help </dev/null 2>&1)
  set -e
  if printf '%s' "$help" | grep -q 'HOSTED MODAL:'; then
    FEATURE_HOSTED_REAP=present
    FEATURE_HOSTED_REAP_WHY="stack prune --help documents the hosted reap"
  else
    FEATURE_HOSTED_REAP=absent
    FEATURE_HOSTED_REAP_WHY="stack prune --help has no HOSTED MODAL section; ADR 0001 §9 PR6 still open"
  fi
}

# ---------------------------------------------------------------------------
# Stack helpers
# ---------------------------------------------------------------------------

env_name() { printf '%s-%s' "$ENV_PREFIX" "$1"; }

# Every sandbox this run creates is recorded here so item 6's orphan audit can
# check for exactly those ids afterwards. Audit-verify; never assume.
record_launched() { # record_launched <sandbox_id>
  [ -n "$1" ] || return 0
  printf '%s\n' "$1" >>"$RESULTS_DIR/launched-sandboxes.txt"
}

stack_up() { # stack_up <slug> <worktree> <environment>
  run_repobox "$1" stack up --hosted modal --local postgres \
    --json --no-input --repo "$2" --environment "$3"
}

stack_down() { # stack_down <slug> <worktree> <environment> [--force]
  local slug=$1 worktree=$2 environment=$3
  shift 3
  run_repobox "$slug" stack down --json --no-input --repo "$worktree" --environment "$environment" "$@"
}

# Subjects of this run whose teardown was refused, and which may therefore
# still hold their worktree's checkout. One entry per refusal, as
# `<worktree><TAB><environment><TAB><error code>`. This exists so a later
# `SKIPPED` can tell "the contract refused me" apart from "an earlier subject
# of this run still holds the checkout" — the 2026-09-06 run reported the
# second as the first, and the two have different fixes.
HELD_CHECKOUTS=()
HELD_SEP=$'\t'

# The environment and error code of the last subject of this run whose teardown
# was refused on this worktree, or nothing when every teardown released.
checkout_holder() { # checkout_holder <worktree>
  local index entry
  for (( index=${#HELD_CHECKOUTS[@]} - 1; index >= 0; index-- )); do
    entry=${HELD_CHECKOUTS[$index]}
    if [ "${entry%%"$HELD_SEP"*}" = "$1" ]; then
      printf '%s' "${entry#*"$HELD_SEP"}"
      return 0
    fi
  done
}

# The error code a named environment's own teardown was refused with, or
# nothing when this run never failed to tear that environment down. Asking
# about the environment the lock names — rather than about the most recent
# refusal on the worktree — is the difference between recognising a subject of
# ours and blaming whichever of ours happened to fail last.
checkout_hold_code() { # checkout_hold_code <worktree> <environment>
  local index entry prefix="$1$HELD_SEP$2$HELD_SEP"
  for (( index=${#HELD_CHECKOUTS[@]} - 1; index >= 0; index-- )); do
    entry=${HELD_CHECKOUTS[$index]}
    if [ "${entry#"$prefix"}" != "$entry" ]; then
      printf '%s' "${entry#"$prefix"}"
      return 0
    fi
  done
}

# A hold this run recorded is only true until that same (worktree, environment)
# tears down. Forgetting it then is what keeps a later refusal from being
# blamed on an environment that has since released.
release_checkout_hold() { # release_checkout_hold <worktree> <environment>
  local index entry prefix="$1$HELD_SEP$2$HELD_SEP" kept=()
  for (( index=0; index < ${#HELD_CHECKOUTS[@]}; index++ )); do
    entry=${HELD_CHECKOUTS[$index]}
    if [ "${entry#"$prefix"}" = "$entry" ]; then
      kept+=("$entry")
    fi
  done
  if [ "${#kept[@]}" -gt 0 ]; then
    HELD_CHECKOUTS=("${kept[@]}")
  else
    HELD_CHECKOUTS=()
  fi
}

# The environment a `hosted_checkout_lock_held` refusal names as the lock's
# current owner. The binary writes it into the message — "another hosted Modal
# launch for environment `<name>` already holds the checkout lock for this
# worktree" (crates/repobox-runtime-modal/src/lock.rs) — and deliberately names
# none when the lock body is unreadable, in which case this prints nothing.
# This is the authority on who holds the lock now; what this run recorded is
# only a memory of who held it then.
lock_owner_environment() { # lock_owner_environment <stderr file>
  local file=$1 line message owner last="" tick='`' marker
  marker="for environment ${tick}"
  [ -f "$file" ] || return 0
  while IFS= read -r line; do
    message=$(printf '%s' "$line" | jq -r '.error.message // empty' 2>/dev/null || true)
    case "$message" in
      *"$marker"*) owner=${message#*"$marker"}; owner=${owner%%"$tick"*} ;;
      *) continue ;;
    esac
    [ -n "$owner" ] && last=$owner
  done <"$file"
  printf '%s' "$last"
}

# Unconditional teardown, run from a cleanup trap. Tries the clean path first,
# then --force, and says which one it needed. Identity is (worktree,
# environment) — never a pathname guess at a record file.
#
# `stack down` is the only disposal path this gate is permitted to use. When
# even --force is refused the honest report is a NOTE naming the error code and
# the environment that may still hold the checkout; reaching around the
# contract to delete a lock file by hand would make the gate lie about the
# thing it exists to check. A failed launch leaving `stack down` refusing with
# `stack_not_running` is repobox#250, fixed there, not worked around here.
teardown_stack() { # teardown_stack <slug> <worktree> <environment>
  local slug=$1 worktree=$2 environment=$3 code
  stack_down "$slug-teardown" "$worktree" "$environment" || true
  if [ "$LAST_EXIT" -ne 0 ]; then
    note "teardown of $environment needed --force (first attempt: $(json_error_code "$LAST_STDERR"))"
    stack_down "$slug-teardown-force" "$worktree" "$environment" --force || true
    if [ "$LAST_EXIT" -ne 0 ]; then
      code=$(json_error_code "$LAST_STDERR")
      note "teardown of $environment FAILED even with --force: ${code:-no parsable error code}; stack down is the only disposal path this gate uses, so $environment may still hold this worktree's checkout"
      HELD_CHECKOUTS+=("$worktree$HELD_SEP$environment$HELD_SEP${code:-unknown}")
    fi
  fi
  if [ "$LAST_EXIT" -eq 0 ]; then
    release_checkout_hold "$worktree" "$environment"
  fi
}

# The reason a launch on <worktree> did not happen, told apart correctly: a
# checkout lock refusal after a teardown of ours was refused on the same
# worktree is this run's own doing, and saying "the contract refused me" there
# sends a reader after the wrong defect.
launch_refusal_reason() { # launch_refusal_reason <what> <worktree> <stderr file>
  local what=$1 worktree=$2 stderr=$3 code holder held_env held_code owner owner_code
  code=$(json_error_code "$stderr")
  if [ "$code" != hosted_checkout_lock_held ]; then
    printf '%s: the contract refused it with %s' "$what" "${code:-no parsable error code}"
    return 0
  fi
  holder=$(checkout_holder "$worktree")
  held_env=${holder%%"$HELD_SEP"*}
  held_code=${holder#*"$HELD_SEP"}
  owner=$(lock_owner_environment "$stderr")
  owner_code=""
  [ -n "$owner" ] && owner_code=$(checkout_hold_code "$worktree" "$owner")
  if [ -n "$owner_code" ]; then
    printf '%s: %s, and the lock names environment %s — an earlier subject of this run, whose own teardown was refused with %s' \
      "$what" "$code" "$owner" "$owner_code"
  elif [ -n "$owner" ]; then
    printf '%s: %s; the lock names environment %s, which is not an environment this run failed to tear down' \
      "$what" "$code" "$owner"
  elif [ -n "$holder" ]; then
    printf '%s: %s naming no owning environment (an unreadable lock body); the last teardown of ours refused on this worktree was %s, with %s, so it may be the holder' \
      "$what" "$code" "$held_env" "$held_code"
  else
    printf '%s: the contract refused it with %s' "$what" "$code"
  fi
}

# Whether a worktree's status probe named the sandbox its launch reported.
# `unreadable` is deliberately its own answer: an id that could not be read is
# not an id that matched, and two empty strings are not agreement.
sandbox_match_class() { # sandbox_match_class <launch id> <status id>
  if [ -z "$1" ] || [ -z "$2" ] || [ "$1" = null ] || [ "$2" = null ]; then
    printf unreadable
  elif [ "$1" = "$2" ]; then
    printf match
  else
    printf mismatch
  fi
}

# Sets SANDBOX_ID rather than printing it, for the same reason
# `require_primary_stack` sets REQUIRE_REASON: this runs a captured command, and
# `count_interventions` inside a `$( )` increments a counter in a shell that is
# about to be discarded. `intervention_count` must be 0 by contract, and the way
# a required-zero counter stays 0 is by quietly losing its increments.
SANDBOX_ID=""

sandbox_id_of() { # sandbox_id_of <worktree> <environment>
  run_repobox "status-probe-$(printf '%s' "$2" | tr '/' '-')" \
    stack status --json --no-input --repo "$1" --environment "$2"
  SANDBOX_ID=$(json_last_data "$LAST_STDOUT" | jq -r '.runtime.sandbox_id // empty' 2>/dev/null || true)
}

# The launch record for a sandbox id, located by matching its contents rather
# than by constructing the path. ADR 0001 §8 puts it under
# workspaces/<workspace id>/<environment component>/hosted/modal/<launch id>.json,
# and the environment component is a derived slug, so a constructed path is a
# guess and a guess is how a cleanup races the wrong file.
find_record_files() { # find_record_files <sandbox_id> <environment>
  local sandbox=$1 environment=$2 file
  [ -d "$STATE_ROOT" ] || return 0
  find "$STATE_ROOT" -type f -name '*.json' -path '*/hosted/modal/*' 2>/dev/null |
    while IFS= read -r file; do
      if jq -e --arg s "$sandbox" --arg e "$environment" \
        'select(.sandbox_id == $s and .environment == $e)' "$file" >/dev/null 2>&1; then
        printf '%s\n' "$file"
      fi
    done
}

# ---------------------------------------------------------------------------
# Item 1 — cold-agent boot
#
# Contract: `stack up --hosted modal` runs a host-side readiness gate before it
# may report success; `000` and `502` are not ready, only `200` is; the only
# opt-out reports `readiness: not_checked`, never `ready`
# (docs/agent-contract.md, "After the tunnels exist…"). `seed_role_verified` is
# the supervisor's own phase stamp, written to /tmp/neura-logs/phases.tsv
# and echoed into supervisor.log by `phase()`.
# ---------------------------------------------------------------------------

PRIMARY_ENV=""
PRIMARY_SANDBOX=""
PRIMARY_LIVE=0

# The exact command registered for the primary's teardown, so it can be dropped
# once it has been run rather than popped blind off the top of the stack.
PRIMARY_TEARDOWN_CMD=""

register_primary_teardown() {
  PRIMARY_TEARDOWN_CMD="teardown_stack primary '$PRIMARY_WORKTREE' '$PRIMARY_ENV'"
  push_run_cleanup "$PRIMARY_TEARDOWN_CMD"
}

# Run the primary's registered teardown now, at the end of the phase that
# registered it, and drop the registration so the run-scoped drain does not run
# `stack down` a second time against a released stack.
#
# A failed launch may still hold this worktree's checkout, and every later
# subject of the run — `--launch-if-needed`, item 6's disposal subject, item 6's
# reap subject — targets that same worktree. Leaving the teardown to the exit
# trap is what made items 2, 3, 5 and 6 SKIP on `hosted_checkout_lock_held`
# refusals this script itself created (#253). The teardown stays unconditional
# and by (worktree, environment) identity; only its timing moves.
drain_primary_teardown() {
  [ -n "$PRIMARY_ENV" ] || return 0
  teardown_stack primary "$PRIMARY_WORKTREE" "$PRIMARY_ENV"
  if [ -n "$PRIMARY_TEARDOWN_CMD" ]; then
    forget_run_cleanup "$PRIMARY_TEARDOWN_CMD"
    PRIMARY_TEARDOWN_CMD=""
  fi
  PRIMARY_LIVE=0
}

# `command_to_ready_seconds` is a claim about readiness, not about how long a
# command took to fail. A launch that observed no `200` records `n/a` with the
# failure's error code beside it: the 2026-09-06 run wrote `76` for a launch
# that died with `hosted_sandbox_exited`, and an orchestrator reading
# `76 <= 300` off metrics.tsv alone would conclude the stack came up fast (#251).
record_command_to_ready() { # record_command_to_ready <elapsed> <launch exit> <ready class> <stderr file>
  local elapsed=$1 launch_exit=$2 ready_class=$3 stderr=$4 why code
  if [ "$launch_exit" -eq 0 ] && [ "$ready_class" = 200 ]; then
    metric command_to_ready_seconds "$elapsed"
    return 0
  fi
  if [ "$launch_exit" -ne 0 ]; then
    code=$(json_error_code "$stderr")
    why="the launch exited $launch_exit with ${code:-no parsable error code}"
  else
    why="the launch exited 0 but emitted no hosted_ready http_class=200 (saw: ${ready_class:-none})"
  fi
  metric command_to_ready_seconds n/a \
    "$why, so no 200 was observed; ${elapsed}s is this launch's time to exit, which is not a time to ready"
}

phase_1_preflight() {
  env_present MODAL_TOKEN_ID || { printf 'MODAL_TOKEN_ID is not present in the environment'; return 1; }
  env_present MODAL_TOKEN_SECRET || { printf 'MODAL_TOKEN_SECRET is not present in the environment'; return 1; }
  command -v uv >/dev/null 2>&1 || { printf 'uv is not on PATH; --hosted modal would fail hosted_sdk_unavailable (exit 2)'; return 1; }
  [ -f "$PRIMARY_WORKTREE/scripts/modal_neura_start.sh" ] ||
    { printf 'the primary worktree has no scripts/modal_neura_start.sh; the launch would fail hosted_start_script_missing (exit 2)'; return 1; }
  return 0
}

phase_1() {
  local reason started finished elapsed readiness ready_class failure_code phases_seen=""
  item_begin
  PRIMARY_ENV=$(env_name primary)
  if ! reason=$(phase_1_preflight); then
    item_check 1 preflight SKIPPED "$reason"
    item_end 1 ""
    return 0
  fi
  item_check 1 preflight PASS "modal credentials present by name, uv on PATH, start script in the checkout"

  register_primary_teardown
  started=$(now_seconds)
  stack_up boot-up "$PRIMARY_WORKTREE" "$PRIMARY_ENV"
  finished=$(now_seconds)
  elapsed=$((finished - started))

  if [ "$LAST_EXIT" -ne 0 ]; then
    failure_code=$(json_error_code "$LAST_STDERR")
    record_command_to_ready "$elapsed" "$LAST_EXIT" "" "$LAST_STDERR"
    item_check 1 exit_zero FAIL "stack up exited $LAST_EXIT with ${failure_code:-no parsable error code}"
    item_check 1 command_to_ready SKIPPED "command_to_ready_seconds=n/a beside ${failure_code:-no parsable error code}: no 200 was observed, so this launch has no time to ready"
    # Before anything else in this run touches this worktree.
    drain_primary_teardown
    item_end 1 ""
    return 0
  fi
  item_check 1 exit_zero PASS "stack up exited 0"
  PRIMARY_LIVE=1

  ready_class=$(event_field "$LAST_STDOUT" hosted_ready '.http_class')
  record_command_to_ready "$elapsed" 0 "$ready_class" "$LAST_STDERR"
  if [ "$ready_class" = "200" ]; then
    item_check 1 api_health_200 PASS "hosted_ready http_class=200 path=$(event_field "$LAST_STDOUT" hosted_ready '.path')"
  else
    item_check 1 api_health_200 FAIL "no hosted_ready event with http_class 200 (saw: ${ready_class:-none})"
  fi

  readiness=$(json_last_data "$LAST_STDOUT" | jq -r '.runtime.readiness // empty' 2>/dev/null || true)
  if [ "$readiness" = ready ]; then
    item_check 1 readiness_ready PASS "result envelope runtime.readiness=ready"
  else
    item_check 1 readiness_ready FAIL "result envelope runtime.readiness=${readiness:-absent}, which never means ready"
  fi

  PRIMARY_SANDBOX=$(event_field "$LAST_STDOUT" hosted_runtime '.sandbox_id')
  record_launched "$PRIMARY_SANDBOX"

  # seed_role_verified. The supervisor's phases.tsv is not a `stack logs`
  # source (the sources are the .log files under LOG_DIR), but `phase()` echoes
  # every stamp into the supervisor's own stdout, which is teed to
  # supervisor.log. The stronger read — the TSV itself — needs in-sandbox exec.
  run_repobox boot-supervisor-log stack logs supervisor --tail 4000 --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
  if [ "$LAST_EXIT" -eq 0 ] && grep -q 'seed_role_verified' "$LAST_STDOUT"; then
    phases_seen=supervisor.log
  fi
  if [ -z "$phases_seen" ]; then
    ensure_hosted_exec_probed
  fi
  if [ -z "$phases_seen" ] && [ "$FEATURE_HOSTED_EXEC" = present ]; then
    run_repobox boot-phases-tsv stack exec --json --no-input \
      --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV" -- \
      cat /tmp/neura-logs/phases.tsv
    if [ "$LAST_EXIT" -eq 0 ] && grep -q 'seed_role_verified' "$LAST_STDOUT"; then
      phases_seen=phases.tsv
    fi
  fi
  if [ -n "$phases_seen" ]; then
    item_check 1 seed_role_verified PASS "supervisor stamped seed_role_verified, read from $phases_seen"
  else
    item_check 1 seed_role_verified FAIL "no seed_role_verified stamp in the supervisor log or phases.tsv"
  fi

  # A budget is a statement about time to ready, so it is only answerable when
  # a 200 was observed; measuring an unready launch against it is the same
  # mistake as recording its elapsed time as the metric (#251).
  if [ "$ready_class" != "200" ]; then
    item_check 1 within_budget SKIPPED "no observed 200, so there is no command-to-ready to measure against ${READY_BUDGET_SECONDS}s"
  elif [ "$elapsed" -le "$READY_BUDGET_SECONDS" ]; then
    item_check 1 within_budget PASS "command-to-ready ${elapsed}s <= ${READY_BUDGET_SECONDS}s"
  else
    item_check 1 within_budget FAIL "command-to-ready ${elapsed}s > ${READY_BUDGET_SECONDS}s"
  fi

  item_end 1 "one command reached genuine readiness in ${elapsed}s"
}

# ---------------------------------------------------------------------------
# Item 2 — observability true
# ---------------------------------------------------------------------------

# Sets REQUIRE_REASON and returns 1 when there is no primary stack.
#
# The reason is a global rather than this function's stdout on purpose. Called
# as `reason=$(require_primary_stack)` it runs in a subshell, and a subshell
# discards everything this function exists to establish: `PRIMARY_ENV`,
# `PRIMARY_LIVE`, `PRIMARY_SANDBOX`, and — worst — the `push_run_cleanup`
# registration. Under `--launch-if-needed` that made the gate launch a billed
# sandbox and register a teardown that died with the subshell, leaving the
# sandbox to the 6h compile-time TTL. Every later `--environment` argument was
# empty, too, because `PRIMARY_ENV` never made it back to the caller.
REQUIRE_REASON=""

require_primary_stack() {
  REQUIRE_REASON=""
  if [ "$PRIMARY_LIVE" -eq 1 ]; then
    return 0
  fi
  PRIMARY_ENV=${PRIMARY_ENV:-$(env_name primary)}
  sandbox_id_of "$PRIMARY_WORKTREE" "$PRIMARY_ENV"
  if [ -n "$SANDBOX_ID" ] && [ "$SANDBOX_ID" != null ]; then
    PRIMARY_SANDBOX=$SANDBOX_ID
    PRIMARY_LIVE=1
    return 0
  fi
  if [ "$LAUNCH_IF_NEEDED" -eq 1 ]; then
    register_primary_teardown
    stack_up launch-if-needed "$PRIMARY_WORKTREE" "$PRIMARY_ENV"
    if [ "$LAST_EXIT" -eq 0 ]; then
      PRIMARY_SANDBOX=$(event_field "$LAST_STDOUT" hosted_runtime '.sandbox_id')
      record_launched "$PRIMARY_SANDBOX"
      PRIMARY_LIVE=1
      return 0
    fi
    REQUIRE_REASON="no live primary stack, and $(launch_refusal_reason '--launch-if-needed could not launch one' "$PRIMARY_WORKTREE" "$LAST_STDERR")"
    drain_primary_teardown
    return 1
  fi
  REQUIRE_REASON="no live primary stack for $PRIMARY_ENV; run --phase 1 first or pass --launch-if-needed"
  return 1
}

# What the pre-#255 `stack url` fallback did, told apart.
#
# The resolver's precedence is flag, then `REPOBOX_ENV`, then the git branch. A
# binary that honours `REPOBOX_ENV` looks for the environment the gate names and
# answers for it. One that predates the variable falls through to the branch —
# and a worktree at a detached HEAD has no branch, so it looks for
# `detached-<sha>` and answers `stack_not_running` about an environment that was
# never asked for (#268). That is a gap in the pinned build, not a broken
# gateway, so it is told apart here and reported as a SKIP rather than a FAIL.
#
# The tell is whose environment the refusal is about: a resolver that read
# `REPOBOX_ENV` names ours, one that ignored it names something else.
url_fallback_class() { # url_fallback_class <exit> <stderr file> <environment>
  local exit_code=$1 stderr=$2 environment=$3
  if [ "$exit_code" -eq 0 ]; then
    printf answered
  elif [ "$(json_error_code "$stderr")" = stack_not_running ] &&
    ! grep -qF -- "$environment" "$stderr"; then
    printf env_ignored
  else
    printf refused
  fi
}

# The `stack url` / `stack status` agreement check, as a function so the
# self-test can drive every branch of it without a live stack.
#
# A missing `runtime.gateway_url` is a FAIL, not a SKIP: the contract names it
# on a hosted stack, so a status envelope that omits it while `stack url` names
# one is the disagreement this check exists to catch, in its starkest form.
# Only the case where `stack url` itself named nothing is unanswerable here —
# and `url_gateway` above has already failed for exactly that.
check_url_matches_status() { # check_url_matches_status <url gateway> <status gateway> <scope>
  local gateway=$1 status_gateway=$2 scope=$3
  if [ -z "$gateway" ]; then
    item_check 2 url_matches_status SKIPPED "stack url ($scope) named no gateway to compare; url_gateway carries that outcome"
  elif [ -z "$status_gateway" ]; then
    item_check 2 url_matches_status FAIL "stack url ($scope) named a gateway for $PRIMARY_ENV but stack status carried no runtime.gateway_url, which the contract names on a hosted stack"
  elif [ "$gateway" != "$status_gateway" ]; then
    item_check 2 url_matches_status FAIL "stack url ($scope) and stack status name different gateways for $PRIMARY_ENV; #255 contracts them to be the same value"
  else
    item_check 2 url_matches_status PASS "stack url ($scope) and stack status name the same gateway for $PRIMARY_ENV"
  fi
}

# The `logs --follow` verdict, as a function so the self-test can drive both
# exits without a live stack.
check_logs_follow() { # check_logs_follow <exit> <stdout file> <stderr file>
  local follow_exit=$1 stdout=$2 stderr=$3 eof_reason eof_errors lines
  eof_reason=$(event_field "$stdout" hosted_log_eof '.reason')
  eof_errors=$(event_field "$stdout" hosted_log_eof '.stream_errors')
  if [ "$follow_exit" -ne 0 ] && [ "$follow_exit" -ne 124 ]; then
    item_check 2 logs_follow FAIL "stack logs --follow exited $follow_exit with $(json_error_code "$stderr")"
  elif [ -z "$eof_reason" ]; then
    # The closing event is mandatory however the stream ended, so its absence
    # is a failure at either exit — at 124 it is the ignored-SIGINT defect, and
    # at 0 it is a stream that stopped without saying it had.
    if [ "$follow_exit" -eq 124 ]; then
      item_check 2 logs_follow FAIL "did not exit on SIGINT within ${FOLLOW_SECONDS}s (exit 124): no hosted_log_eof, so the stream never acknowledged the interrupt"
    else
      item_check 2 logs_follow FAIL "stack logs --follow exited 0 with no hosted_log_eof; the stream ended without closing"
    fi
  elif [ "$follow_exit" -eq 124 ] && [ "$eof_reason" != interrupted ]; then
    item_check 2 logs_follow FAIL "did not exit on SIGINT within ${FOLLOW_SECONDS}s (exit 124): hosted_log_eof reason=$eof_reason, not interrupted"
  elif [ "${eof_errors:-absent}" != 0 ]; then
    item_check 2 logs_follow FAIL "hosted_log_eof reported stream_errors=${eof_errors:-absent}, so the stream lost data it did not deliver"
  else
    # Counted inside the payload, not by counting events: the whole tail
    # arrives as a single `hosted_log` whose `line` carries every line at once,
    # so one event is not one line (Refs #256). Blank lines are not diagnostic
    # content and an empty payload splits into exactly one of them, which would
    # otherwise pass this check on a stream that said nothing at all.
    lines=$(jq -r 'select(.event == "hosted_log") | .data.line | split("\n")[] | select(test("\\S"))' <"$stdout" 2>/dev/null |
      grep -cv '^\[redacted' || true)
    [ -n "$lines" ] || lines=0
    if [ "$lines" -gt 0 ]; then
      item_check 2 logs_follow PASS "$lines diagnostic supervisor lines survived the redactor over ${FOLLOW_SECONDS}s, and the stream closed with hosted_log_eof reason=${eof_reason:-none} stream_errors=${eof_errors:-none}"
    else
      item_check 2 logs_follow FAIL "every followed line was dropped whole; the stream is redacted but not diagnostic"
    fi
  fi
}

phase_2() {
  local gateway health_url code source status_json health liveness
  local url_exit url_json status_gateway url_scope url_fallback
  item_begin
  if ! require_primary_stack; then
    item_check 2 prerequisite SKIPPED "$REQUIRE_REASON"
    item_end 2 ""
    return 0
  fi

  # status: health_state live
  run_repobox obs-status stack status --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
  status_json=$(json_last_data "$LAST_STDOUT")
  health=$(printf '%s' "$status_json" |
    jq -r '[.bindings[]? | select(.kind == "code") | .health_state] | unique | join(",")' 2>/dev/null || true)
  liveness=$(printf '%s' "$status_json" | jq -r '.liveness.state // "absent"' 2>/dev/null || true)
  if printf '%s' "$health" | grep -q 'healthy' && ! printf '%s' "$health" | grep -q 'unhealthy'; then
    item_check 2 status_health_state PASS "code bindings report health_state=$health, liveness=$liveness"
  else
    item_check 2 status_health_state FAIL "code binding health_state=${health:-absent}, liveness=$liveness"
  fi

  # url: the gateway for the primary environment, and a working health GET
  #
  # `stack url --environment` is the primary read, now that #255 has landed and
  # the flag resolves the environment exactly as `stack status` does. Run B
  # recorded "stack url returned no gateway" against a live gateway for two
  # reasons at once: the flag did not exist yet, and the envelope it printed was
  # pretty-printed JSON the gate then parsed line by line. The parser is fixed,
  # so this reads what the command actually said.
  #
  # A binary that predates #255 still rejects the flag with `cli_usage_error`,
  # and the gate runs against whatever `--binary` it is given, including a pin
  # older than the flag — so the probe falls back to the bare call and its
  # evidence says which call it made rather than reporting a missing gateway.
  #
  # `stack status`'s own `runtime.gateway_url` is kept as a separate agreement
  # check, because #255 contracts the two to be the same value for a hosted
  # environment: a disagreement is a real defect and neither read is a
  # substitute for the other.
  status_gateway=$(printf '%s' "$status_json" | jq -r '.runtime.gateway_url // empty' 2>/dev/null || true)

  url_scope="asked for $PRIMARY_ENV"
  url_fallback=none
  run_repobox obs-url stack url --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
  if [ "$LAST_EXIT" -ne 0 ] && [ "$(json_error_code "$LAST_STDERR")" = cli_usage_error ]; then
    # This binary predates #255. Dropping the flag is not enough: without it the
    # resolver falls through to the git branch, and these worktrees sit at a
    # detached HEAD, so the bare call looked for `detached-<sha>` and answered
    # `stack_not_running` about an environment nobody asked about (#268). The
    # environment is named the only other way this binary understands.
    url_scope="asked through REPOBOX_ENV, since this binary predates --environment on stack url (#255)"
    run_repobox_env "REPOBOX_ENV=$PRIMARY_ENV" obs-url-bare stack url --json --no-input \
      --repo "$PRIMARY_WORKTREE"
    url_fallback=$(url_fallback_class "$LAST_EXIT" "$LAST_STDERR" "$PRIMARY_ENV")
  fi
  url_exit=$LAST_EXIT
  url_json=$(json_last_data "$LAST_STDOUT")
  gateway=$(printf '%s' "$url_json" | jq -r '.gateway // empty' 2>/dev/null || true)
  health_url=$(printf '%s' "$url_json" | jq -r '.urls.health // empty' 2>/dev/null || true)

  if [ "$url_fallback" = env_ignored ]; then
    item_check 2 url_gateway SKIPPED "this binary predates both --environment on stack url (#255) and REPOBOX_ENV, so there is no way to ask it about $PRIMARY_ENV: it resolved the environment from a detached-HEAD worktree's branch and refused with stack_not_running about one nobody asked for${PIN_SHA:+ (pin ${PIN_SHA:0:12})}"
  elif [ "$url_exit" -ne 0 ]; then
    item_check 2 url_gateway FAIL "stack url ($url_scope) exited $url_exit with $(json_error_code "$LAST_STDERR")"
  elif [ -z "$gateway" ]; then
    item_check 2 url_gateway FAIL "stack url ($url_scope) exited 0 but named no gateway"
  elif printf '%s' "$gateway" | grep -q '?'; then
    item_check 2 url_gateway FAIL "gateway URL carries a query string, which the contract forbids"
  elif [ -z "$health_url" ]; then
    item_check 2 url_gateway FAIL "stack url ($url_scope) named a gateway but no urls.health to GET"
  else
    code=$(curl_status "$health_url")
    if [ "$code" = 200 ]; then
      item_check 2 url_gateway PASS "GET $(mask_url "$health_url") answered 200, from stack url ($url_scope)"
    else
      item_check 2 url_gateway FAIL "GET $(mask_url "$health_url") answered ${code:-000}"
    fi
  fi

  check_url_matches_status "$gateway" "$status_gateway" "$url_scope"

  # logs --follow: streams redacted-but-diagnostic supervisor lines
  #
  # `--follow` has no call deadline by contract, so the interrupt is ours to
  # send — and GNU `timeout` reports 124 whenever it had to signal at all, not
  # only when the child ignored the signal. 124 is therefore the ordinary exit
  # for a stream that shut down cleanly on SIGINT, and what tells the two apart
  # is the contract's own closing event: `hosted_log_eof` with
  # `reason: interrupted` and no stream errors. A 124 with no such event is the
  # real "ignored SIGINT" defect, and only that fails here.
  follow_supervisor_log obs-follow
  check_logs_follow "$LAST_EXIT" "$LAST_STDOUT" "$LAST_STDERR"

  # authed round-trip
  authed_round_trip "$gateway"

  item_end 2 "status, url, logs and an authed read all answered from the running sandbox"
}

# `--write-out '%{http_code}'` prints whatever curl knows even when curl then
# exits non-zero, so `curl … || printf '000'` prints *both*: a request killed by
# `--max-time` after the response line yields `200000`, and `case … in 2*)`
# matches that. The status is read once, from `--write-out` alone, and an empty
# read — curl never got far enough to write one — becomes `000`.
curl_status() { # curl_status <url>
  local url=$1 code=""
  [ -n "$url" ] || { printf '000'; return 0; }
  command -v curl >/dev/null 2>&1 || { printf '000'; return 0; }
  code=$(curl --silent --show-error --max-time 20 --output /dev/null \
    --write-out '%{http_code}' "$url" 2>/dev/null) || true
  printf '%s' "${code:-000}"
}

follow_supervisor_log() { # follow_supervisor_log <slug>
  if ! command -v timeout >/dev/null 2>&1; then
    LAST_EXIT=1
    return 0
  fi
  # `--follow` has no call deadline by contract; the interrupt is ours to send,
  # and an interrupt exits 0 with hosted_log_eof reason=interrupted.
  run_capture "$1" timeout --signal=INT --kill-after=15s "${FOLLOW_SECONDS}s" \
    env REPOBOX_NO_UPDATE_CHECK=1 "$BINARY" stack logs supervisor --follow --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
}

# ---------------------------------------------------------------------------
# Item 2's authed leg.
#
# Two lanes, because the credential involved is one repobox deliberately never
# emits. `DEV_LOGIN_SECRET` is derived per launch and is never written to a
# record, an event or a log line (docs/agent-contract.md,
# `hosted_supervisor_contract`), so the host only has it if an operator already
# had it.
#
#   host    — the gate's own environment carries DEV_LOGIN_SECRET. The value
#             reaches curl through a 0600 config file, never argv.
#   sandbox — in-sandbox exec, where the value is already in the environment
#             and never crosses to the host at all. Needs ADR 0001 PR7.
#
# Neither available is SKIPPED, never PASS.
#
# One nuance the runbook repeats: the certified sandbox runs with
# NEURA_SANDBOX_E2E_AUTH=1, so an *unauthenticated* read of the data path
# also answers 200. The proof that a sign-in happened is the session cookie,
# which is why that is its own sub-check.
# ---------------------------------------------------------------------------

AUTH_TMP=""

# The session cookie a jar carries, or nothing. A Netscape cookie jar puts the
# name in the sixth tab-separated field, so a substring match over the whole
# file would also fire on a *path*, a domain or a value that happened to
# contain the name — this reads the field.
#
# Both names are accepted because they mean different postures, and the caller
# reports which one it got: `neura-sandbox-session` is what the certified
# sandbox sets under NEURA_SANDBOX_E2E_AUTH=1, `wos-session` is the real
# WorkOS session of a non-E2E posture.
session_cookie_in_jar() { # session_cookie_in_jar <jar file>
  local jar=$1 want found
  [ -f "$jar" ] || return 0
  for want in $AUTH_SESSION_COOKIES; do
    found=$(awk -F'\t' -v want="$want" '$6 == want { print $6; exit }' "$jar" 2>/dev/null || true)
    if [ -n "$found" ]; then
      printf '%s' "$found"
      return 0
    fi
  done
}


authed_round_trip() { # authed_round_trip <gateway>
  local gateway=$1 lane=$AUTH_MODE

  if [ "$lane" = off ]; then
    item_check 2 authed_round_trip SKIPPED "--auth-mode off"
    return 0
  fi
  if [ "$lane" = auto ]; then
    if env_present DEV_LOGIN_SECRET; then
      lane=host
    else
      ensure_hosted_exec_probed
      if [ "$FEATURE_HOSTED_EXEC" = present ]; then
        lane=sandbox
      else
        item_check 2 authed_round_trip SKIPPED \
          "no DEV_LOGIN_SECRET in this environment and no in-sandbox exec to borrow the sandbox's copy ($FEATURE_HOSTED_EXEC_WHY)"
        return 0
      fi
    fi
  fi

  case "$lane" in
    host) authed_round_trip_host "$gateway" ;;
    sandbox) authed_round_trip_sandbox ;;
  esac
}

# The host lane's sign-in request, one argument per line, so the self-test can
# read exactly what will be sent without a gateway to send it to. The host lane
# needs a live stack and a DEV_LOGIN_SECRET to run at all, so this is the only
# place a regression in its request shape — the method, the query string, the
# redirect follow, the jar, or the kept body — can be caught offline.
host_login_curl_args() { # host_login_curl_args <config> <jar> <body> <gateway>
  printf '%s\n' --config "$1" --silent --show-error --max-time 30 \
    --cookie-jar "$2" --cookie "$2" --location --output "$3" \
    --write-out '%{http_code}' "${4%/}$AUTH_LOGIN_PATH?$AUTH_LOGIN_QUERY"
}

authed_round_trip_host() { # authed_round_trip_host <gateway>
  local gateway=$1 config jar body login_body cookie_name login_code data_code source
  local -a login_args=()
  if [ -z "$gateway" ]; then
    item_check 2 authed_round_trip SKIPPED "no gateway URL to sign in against"
    return 0
  fi
  if ! env_present DEV_LOGIN_SECRET; then
    item_check 2 authed_round_trip SKIPPED "--auth-mode host but DEV_LOGIN_SECRET is absent from this environment"
    return 0
  fi
  command -v curl >/dev/null 2>&1 || {
    item_check 2 authed_round_trip SKIPPED "curl is not on PATH"
    return 0
  }

  AUTH_TMP=$(mktemp -d)
  chmod 700 "$AUTH_TMP"
  push_phase_cleanup "rm -rf '$AUTH_TMP'"
  config="$AUTH_TMP/curlrc"
  jar="$AUTH_TMP/cookies"
  body="$AUTH_TMP/body.json"
  # The secret reaches curl through a 0600 config file. Never argv: every agent
  # tool call is a fresh shell and argv is world-readable in /proc.
  ( umask 077; printf 'header = "x-dev-login-secret: %s"\n' "$DEV_LOGIN_SECRET" >"$config" )

  # The certified callers' request, with the secret header kept because this
  # lane is not loopback: a GET carrying `persona` and `to`, following the
  # redirect that sets the cookie, with the jar both read and written. A POST
  # with no query string — what this used to send — is not the request the
  # route answers (#270).
  #
  # The login body is captured rather than discarded: a non-2xx here is the one
  # response whose body says why, and `--output /dev/null` threw it away. It
  # lands in the results directory with every other child's output, which is
  # where the leak scanner looks; the console line carries the status only.
  login_body="$RESULTS_DIR/capture/authed-login.body"
  mapfile -t login_args < <(host_login_curl_args "$config" "$jar" "$login_body" "$gateway")
  login_code=$(curl "${login_args[@]}" 2>/dev/null) || true
  login_code=${login_code:-000}
  rm -f "$config"

  # Exactly three digits, compared as a number. A prefix glob on a status that
  # curl may have written twice reads `200000` as a 2xx.
  if printf '%s' "$login_code" | grep -Eq '^[23][0-9]{2}$'; then
    item_check 2 authed_signin PASS "GET $AUTH_LOGIN_PATH?$AUTH_LOGIN_QUERY answered $login_code"
  else
    item_check 2 authed_signin FAIL "GET $AUTH_LOGIN_PATH?$AUTH_LOGIN_QUERY answered $login_code; the response body is in capture/authed-login.body"
    return 0
  fi

  cookie_name=$(session_cookie_in_jar "$jar")
  if [ -n "$cookie_name" ]; then
    item_check 2 authed_session_cookie PASS "the sign-in set a $cookie_name cookie"
  else
    item_check 2 authed_session_cookie FAIL "the jar carries none of: $AUTH_SESSION_COOKIES; the read below would prove only the E2E auth bypass"
  fi

  data_code=$(curl --silent --show-error --max-time 30 --cookie "$jar" \
    --output "$body" --write-out '%{http_code}' "${gateway%/}$AUTH_DATA_PATH" 2>/dev/null) || true
  data_code=${data_code:-000}
  source=$(jq -r '.source // empty' <"$body" 2>/dev/null || true)
  printf 'status=%s source=%s\n' "$data_code" "${source:-none}" >"$RESULTS_DIR/capture/authed-read.txt"
  if [ "$data_code" = 200 ] && [ "$source" = "$AUTH_EXPECT_SOURCE" ]; then
    item_check 2 authed_round_trip PASS "GET $AUTH_DATA_PATH answered 200 source:$source"
  else
    item_check 2 authed_round_trip FAIL "GET $AUTH_DATA_PATH answered ${data_code} source:${source:-none}, wanted 200 source:$AUTH_EXPECT_SOURCE"
  fi
}

# One `AUTHED`-family marker line out of a `stack exec` capture, whole. The
# markers travel inside JSON strings in the JSONL the exec streams, which is
# why the match stops at a quote, and the last one wins because a retry would
# append rather than replace.
authed_marker_line() { # authed_marker_line <capture file> <marker>
  local file=$1 marker=$2
  [ -f "$file" ] || return 0
  grep -o "$marker [^\"]*" "$file" 2>/dev/null | tail -1 || true
}

# The in-sandbox cookie verdict, as a function so the self-test can drive it
# from a recorded assertion line — including the failure that carries the login
# body, which is the case a live sandbox would be needed to produce.
check_authed_session_cookie() { # check_authed_session_cookie <assertion line> <body excerpt>
  local line=$1 body_line=$2 cookie_name login_port signin_header
  cookie_name=$(printf '%s' "$line" | sed -n 's/.*signed_in_jar=\([^ ]*\).*/\1/p')
  # Named in the evidence because which port answered is the whole of #277: the
  # same request is a 403 through nginx and a sign-in against the frontend.
  login_port=$(printf '%s' "$line" | sed -n 's/.*login_port=\([^ ]*\).*/\1/p')
  # Whether there was a secret to send — never what it was.
  signin_header=$(printf '%s' "$line" | sed -n 's/.*signin_header=\([^ ]*\).*/\1/p')
  if [ -n "$cookie_name" ] && [ "$cookie_name" != none ]; then
    item_check 2 authed_session_cookie PASS "the in-sandbox sign-in on port ${login_port:-unknown} set a $cookie_name cookie, with the dev-login secret header ${signin_header:-unreported}"
  elif [ "$signin_header" = absent ]; then
    # A missing credential is not a failed sign-in, and saying "no cookie"
    # would send a reader looking at the route. The posture exports
    # DEV_LOGIN_LOOPBACK=false, so without this variable nothing can clear the
    # route's check and the sign-in was never going to succeed.
    item_check 2 authed_session_cookie FAIL "DEV_LOGIN_SECRET is not in the sandbox environment, so no dev-login header could be sent; the certified posture sets DEV_LOGIN_LOOPBACK=false, which leaves the secret the only thing that clears the route — $line${body_line:+; body: $body_line}"
  else
    item_check 2 authed_session_cookie FAIL "the jar carries none of: $AUTH_SESSION_COOKIES — $line${body_line:+; body: $body_line}"
  fi
}

# The in-sandbox sign-in, as text, so the self-test can parse and read the
# request it will send without needing a sandbox to send it from.
# Runs entirely inside the sandbox, and does need the dev-login secret.
#
# Loopback alone does not clear the route: the certified posture exports
# `DEV_LOGIN_LOOPBACK=false` to the frontend
# (modal_neura_start.sh, FRONTEND_ENV), so `loopbackBypassAllowed` returns
# false before it tests anything about the request, and
# `if (!loopbackBypassAllowed(req) && !secretOk(provided))` leaves the secret as
# the only thing that can clear it. On a GET the route reads
# `x-dev-login-secret` first and `?secret=` second (neura-frontend
# src/app/api/dev/login/route.ts) — this sends the header and never the query
# form, because a credential in a query string is one of the shapes the leak
# scanner exists to catch.
#
# The value is read from the sandbox's own environment into a mode-600 curl
# config *inside the sandbox*, and never crosses to the host: not into argv,
# which is world-readable in /proc; not into the transcript; not into any
# evidence line. What crosses back is `signin_header=sent|absent` — whether
# there was a secret to send, never what it was.
#
# That field is named `signin_header` rather than the obvious `secret_header`
# because the sandbox's own redactor masks any assignment whose name *contains*
# SECRET, and would have handed the parse `signin_header=[redacted]` forever.
# `dev_login_header` is worse: DEV_LOGIN drops the whole line. A unit test
# beside that rule pins the name that survives.
#
# The request mirrors the certified callers exactly (platform
# `scripts/certify-stack.sh` at 6ef07bc4): a GET carrying `persona` and `to`,
# `-L` to follow the redirect that sets the cookie, and the jar both read and
# written — *to the frontend's own port*, which is what they target and what
# this used to get wrong.
#
# Through nginx on 8080 the sign-in is refused 403 and the E2E branch never
# runs. The proxy sets `X-Forwarded-Proto https` unconditionally
# (modal_neura_start.sh), and the route's `loopbackBypassAllowed` returns
# false the moment that header says https — before it ever looks at the host
# (neura-frontend src/app/api/dev/login/route.ts). The
# `NEURA_SANDBOX_E2E_AUTH` branch sits *after* that check, so no posture can
# rescue a request the loopback test has already rejected (#277).
#
# The data round trip stays on 8080 on purpose: that is the surface the gateway
# actually serves, and a cookie is scoped to a host, not a port, so the jar the
# sign-in filled is sent there unchanged. What this used to send — a POST, no query string, no redirect
# follow, one secret header the route does not read — is not a request that
# route answers, and it reported `login=400 signed_in_jar=no` on every run
# while the read that followed passed (#270).
#
# On a non-2xx/3xx the first line of the body crosses back, truncated: that is
# the diagnostic `-o /dev/null` was throwing away, and the sandbox's own
# redactor masks it on the way out.
# shellcheck disable=SC2016 # every $ below must expand inside the sandbox, never here
sandbox_authed_script() {
  printf '%s' 'set -eu
command -v curl >/dev/null 2>&1 || { echo "AUTHED unavailable=curl"; exit 0; }
d=$(mktemp -d); trap "rm -rf $d" EXIT
umask 077
# --- port resolution ---
p='"$AUTH_FRONTEND_PORT"'
if [ '"$AUTH_FRONTEND_PORT_EXPLICIT"' -eq 0 ]; then
  case "${FE_PORT:-}" in
    "" | *[!0-9]*) ;;
    *) if [ "$FE_PORT" -ge 1 ] && [ "$FE_PORT" -le 65535 ]; then p=$FE_PORT; fi ;;
  esac
fi
# --- end port resolution ---
# --- secret header ---
h=absent
: >"$d/curlrc"
chmod 600 "$d/curlrc"
if [ -n "${DEV_LOGIN_SECRET:-}" ]; then
  printf '"'"'header = "x-dev-login-secret: %s"\n'"'"' "$DEV_LOGIN_SECRET" >"$d/curlrc"
  h=sent
fi
# --- end secret header ---
l=$(curl --config "$d/curlrc" -sS -c "$d/jar" -b "$d/jar" -L -o "$d/login" -w "%{http_code}" --max-time 20 \
  "http://127.0.0.1:$p'"$AUTH_LOGIN_PATH"'?'"$AUTH_LOGIN_QUERY"'" || echo 000)
rm -f "$d/curlrc"
c=none
for want in '"$AUTH_SESSION_COOKIES"'; do
  if awk -F"\t" -v want="$want" \
    "\$6 == want { found = 1 } END { exit found ? 0 : 1 }" "$d/jar" 2>/dev/null; then
    c=$want
    break
  fi
done
s=$(curl -s -o "$d/body" -w "%{http_code}" -b "$d/jar" "http://127.0.0.1:8080'"$AUTH_DATA_PATH"'" || echo 000)
src=$(sed -n "s/.*\"source\"[ ]*:[ ]*\"\([a-z_-]*\)\".*/\1/p" "$d/body" | head -1)
echo "AUTHED login=$l login_port=$p signin_header=$h signed_in_jar=$c data=$s source=${src:-none}"
case "$l" in
  2*|3*) ;;
  *) echo "AUTHED_BODY $(head -c 300 "$d/login" | tr "\n\t" "  ")" ;;
esac'
}

authed_round_trip_sandbox() {
  local script line body_line cookie_name
  ensure_hosted_exec_probed
  if [ "$FEATURE_HOSTED_EXEC" != present ]; then
    item_check 2 authed_round_trip SKIPPED "in-sandbox exec is not available: $FEATURE_HOSTED_EXEC_WHY"
    return 0
  fi
  script=$(sandbox_authed_script)
  run_repobox obs-authed-exec stack exec --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV" -- bash -lc "$script"
  line=$(authed_marker_line "$LAST_STDOUT" AUTHED)
  if [ -z "$line" ]; then
    item_check 2 authed_round_trip FAIL "in-sandbox sign-in produced no assertion line (exec exit $LAST_EXIT, $(json_error_code "$LAST_STDERR"))"
    return 0
  fi
  case "$line" in
    *unavailable=curl*)
      item_check 2 authed_round_trip SKIPPED "the sandbox has no curl to sign in with"
      return 0 ;;
  esac
  # Only present when the sign-in did not answer 2xx/3xx.
  body_line=$(authed_marker_line "$LAST_STDOUT" AUTHED_BODY)
  body_line=${body_line#AUTHED_BODY }
  check_authed_session_cookie "$line" "$body_line"
  if printf '%s' "$line" | grep -q "data=200" && printf '%s' "$line" | grep -q "source=$AUTH_EXPECT_SOURCE"; then
    item_check 2 authed_round_trip PASS "in-sandbox authed read: $line"
  else
    item_check 2 authed_round_trip FAIL "in-sandbox authed read did not reach 200 source:$AUTH_EXPECT_SOURCE — $line"
  fi
}

# ---------------------------------------------------------------------------
# Item 3 — `stack exec` returns the child's real exit code
#
# Contract: after a `stack exec` child that started and completed — including a
# non-zero wait status, including Unix signal death mapped as `128+signal` —
# repobox emits a JSONL `result` event carrying `exit_code` and terminates with
# that same code (docs/agent-contract.md, Exit codes). While a hosted record
# exists and PR7 has not landed, the honest answer is
# `hosted_exec_unsupported` (exit 2), and this item is SKIPPED.
# ---------------------------------------------------------------------------

probe_hosted_exec() {
  local code
  run_repobox exec-probe stack exec --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV" -- /bin/sh -c 'exit 0'
  code=$(json_error_code "$LAST_STDERR")
  case "$code" in
    hosted_exec_unsupported|hosted_operation_unsupported)
      FEATURE_HOSTED_EXEC=absent
      FEATURE_HOSTED_EXEC_WHY="the binary answers $code (exit $LAST_EXIT); ADR 0001 PR7 still open"
      ;;
    "")
      if [ "$LAST_EXIT" -eq 0 ]; then
        FEATURE_HOSTED_EXEC=present
        FEATURE_HOSTED_EXEC_WHY="stack exec ran in the sandbox and exited 0"
      else
        FEATURE_HOSTED_EXEC=absent
        FEATURE_HOSTED_EXEC_WHY="stack exec exited $LAST_EXIT with no error code"
      fi
      ;;
    *)
      FEATURE_HOSTED_EXEC=absent
      FEATURE_HOSTED_EXEC_WHY="stack exec answered $code (exit $LAST_EXIT)"
      ;;
  esac
}

# Probe lazily, at every consumer, because the probe needs a live sandbox and
# so cannot run in `main` beside `probe_hosted_reap`.
#
# It used to be called from `phase_3` alone, which runs *after* the two other
# consumers — item 1's `phases.tsv` read and item 2's in-sandbox auth lane.
# Both therefore saw `unknown`, took the absent branch, and reported "in-sandbox
# exec is not available: not probed": an assertion that a capability is missing,
# on the strength of a probe that was never run. That is the exact failure class
# this gate exists to catch, so it must not be the gate's own behaviour.
ensure_hosted_exec_probed() {
  if [ "$FEATURE_HOSTED_EXEC" != unknown ]; then
    return 0
  fi
  if [ "$PRIMARY_LIVE" -ne 1 ] || [ -z "$PRIMARY_ENV" ]; then
    FEATURE_HOSTED_EXEC_WHY="no live primary stack to probe exec against"
    return 0
  fi
  probe_hosted_exec
}

# Sets EXEC_VERDICT and EXEC_EVIDENCE rather than printing them.
#
# Two reasons. The `hosted_exec` `returncode` is asserted here, not merely
# interpolated into the evidence string — the runbook says "each with the
# matching `hosted_exec` `returncode`", and a number that is printed but never
# compared is a claim the gate makes about itself and does not check. And
# `outcome=$(exec_direction …)` ran `run_capture` inside a subshell, so the
# `count_interventions` increments it makes were discarded: `intervention_count`
# is contractually required to be 0, and a counter that silently under-reports
# is how it stays 0.
#
# `returncode` is comparable to the process exit for all three directions
# because the sidecar already normalizes signal death: `normalized_returncode`
# in python/modal_sidecar.py maps a negative wait status to `128 + signal`.
EXEC_VERDICT=SKIPPED
EXEC_EVIDENCE=""

exec_direction() { # exec_direction <slug> <expected exit> <shell argv...>
  local slug=$1 expected=$2; shift 2
  local returncode
  run_repobox "$slug" stack exec --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV" -- "$@"
  returncode=$(event_field "$LAST_STDOUT" hosted_exec '.returncode')
  if [ "$LAST_EXIT" != "$expected" ]; then
    EXEC_VERDICT=FAIL
    EXEC_EVIDENCE="process exit $LAST_EXIT, wanted $expected (hosted_exec returncode=${returncode:-absent}, error $(json_error_code "$LAST_STDERR"))"
  elif [ -z "$returncode" ]; then
    EXEC_VERDICT=FAIL
    EXEC_EVIDENCE="process exit $LAST_EXIT matched the child, but no hosted_exec event carried a returncode to corroborate it"
  elif [ "$returncode" != "$expected" ]; then
    EXEC_VERDICT=FAIL
    EXEC_EVIDENCE="process exit $LAST_EXIT matched the child but hosted_exec returncode=$returncode disagrees; the event and the exit status must be one number"
  else
    EXEC_VERDICT=PASS
    EXEC_EVIDENCE="process exit $LAST_EXIT and hosted_exec returncode=$returncode both matched the child"
  fi
}

phase_3() {
  item_begin
  if ! require_primary_stack; then
    item_check 3 prerequisite SKIPPED "$REQUIRE_REASON"
    item_end 3 ""
    return 0
  fi
  ensure_hosted_exec_probed
  if [ "$FEATURE_HOSTED_EXEC" != present ]; then
    item_check 3 feature SKIPPED "$FEATURE_HOSTED_EXEC_WHY"
    item_end 3 ""
    return 0
  fi
  item_check 3 feature PASS "$FEATURE_HOSTED_EXEC_WHY"

  exec_direction exec-pass 0 /bin/sh -c 'exit 0'
  item_check 3 passing_direction "$EXEC_VERDICT" "$EXEC_EVIDENCE"
  exec_direction exec-fail 42 /bin/sh -c 'exit 42'
  item_check 3 failing_direction "$EXEC_VERDICT" "$EXEC_EVIDENCE"
  exec_direction exec-signal 143 /bin/sh -c 'kill -TERM $$'
  item_check 3 signal_direction "$EXEC_VERDICT" "$EXEC_EVIDENCE"

  item_end 3 "stack exec propagated the child's exit code in both directions"
}

# ---------------------------------------------------------------------------
# Item 4 — concurrent stacks from distinct worktrees
#
# Contract: the checkout lock is per-worktree but records its owning
# environment *and* a per-acquire nonce, so a second launch from the same
# checkout is refused with `hosted_checkout_lock_held` while distinct checkouts
# never collide (docs/agent-contract.md, `hosted_checkout_lock`).
# ---------------------------------------------------------------------------

phase_4() {
  local extras=$((${#WORKTREES[@]} - 1))
  local concurrent index worktree environment slug pids=() ids="" duplicate=0 failures=0
  local collisions=0 crosstalk=0 unreadable=0 sandbox
  item_begin

  concurrent=$extras
  if [ "$PRIMARY_LIVE" -eq 1 ]; then
    concurrent=$((concurrent + 1))
  fi
  if [ "$concurrent" -lt 3 ]; then
    item_check 4 worktree_count SKIPPED \
      "only $concurrent distinct worktrees available (primary live: $PRIMARY_LIVE, extras: $extras); item 4 needs 3"
    item_end 4 ""
    return 0
  fi
  item_check 4 worktree_count PASS "$concurrent distinct worktrees"

  for (( index = 1; index <= extras; index++ )); do
    worktree=${WORKTREES[$index]}
    environment=$(env_name "c$index")
    slug="conc-$index"
    mkdir -p "$RESULTS_DIR/capture"
    push_phase_cleanup "teardown_stack '$slug' '$worktree' '$environment'"
    (
      env REPOBOX_NO_UPDATE_CHECK=1 "$BINARY" stack up --hosted modal --local postgres \
        --json --no-input --repo "$worktree" --environment "$environment" \
        >"$RESULTS_DIR/capture/$slug.stdout" 2>"$RESULTS_DIR/capture/$slug.stderr" </dev/null
      printf '%s\n' "$?" >"$RESULTS_DIR/capture/$slug.exit"
    ) &
    pids+=("$!")
  done
  for index in "${pids[@]}"; do
    wait "$index" || true
  done

  if [ "$PRIMARY_LIVE" -eq 1 ]; then
    ids="$PRIMARY_SANDBOX"
  fi
  for (( index = 1; index <= extras; index++ )); do
    slug="conc-$index"
    worktree=${WORKTREES[$index]}
    environment=$(env_name "c$index")
    count_interventions "$RESULTS_DIR/capture/$slug.stderr"
    if [ "$(cat "$RESULTS_DIR/capture/$slug.exit" 2>/dev/null || printf 1)" != 0 ]; then
      failures=$((failures + 1))
      if [ "$(json_error_code "$RESULTS_DIR/capture/$slug.stderr")" = hosted_checkout_lock_held ]; then
        collisions=$((collisions + 1))
      fi
      continue
    fi
    sandbox=$(event_field "$RESULTS_DIR/capture/$slug.stdout" hosted_runtime '.sandbox_id')
    record_launched "$sandbox"
    case " $ids " in
      *" $sandbox "*) duplicate=$((duplicate + 1)) ;;
    esac
    ids="$ids $sandbox"
    sandbox_id_of "$worktree" "$environment"
    # An id that could not be read is not an id that matched, and two empty
    # strings are not agreement. Comparing extractions without checking that
    # they extracted anything is how run B reported cross-interference between
    # worktrees whose probes had in fact each named their own sandbox
    # correctly — the status envelope simply had not been parsed.
    case "$(sandbox_match_class "$sandbox" "$SANDBOX_ID")" in
      unreadable) unreadable=$((unreadable + 1)) ;;
      mismatch) crosstalk=$((crosstalk + 1)) ;;
    esac
  done

  if [ "$failures" -eq 0 ]; then
    item_check 4 all_launched PASS "$extras concurrent launches from distinct worktrees all exited 0"
  else
    item_check 4 all_launched FAIL "$failures of $extras concurrent launches failed"
  fi
  if [ "$collisions" -eq 0 ]; then
    item_check 4 no_lock_collision PASS "no hosted_checkout_lock_held across distinct checkouts"
  else
    item_check 4 no_lock_collision FAIL "$collisions launches were refused with hosted_checkout_lock_held"
  fi
  if [ "$duplicate" -eq 0 ]; then
    item_check 4 distinct_sandboxes PASS "every concurrent stack reported a distinct sandbox id"
  else
    item_check 4 distinct_sandboxes FAIL "$duplicate concurrent stacks reported an id another stack already had"
  fi
  if [ "$unreadable" -ne 0 ]; then
    item_check 4 no_crosstalk FAIL "could not read a sandbox id for $unreadable of $extras worktrees (the launch event or the status envelope yielded nothing), so cross-interference is unproven here, not disproven"
  elif [ "$crosstalk" -eq 0 ]; then
    item_check 4 no_crosstalk PASS "each worktree's stack status reported that worktree's own sandbox"
  else
    item_check 4 no_crosstalk FAIL "$crosstalk worktrees reported another worktree's sandbox"
  fi

  drain_phase_cleanup
  item_end 4 "$concurrent concurrent stacks, zero cross-interference, zero record or lock collisions"
}

# ---------------------------------------------------------------------------
# Item 5 — failure honesty
#
# Kills the sandbox out of band, then measures how long the read surfaces take
# to stop claiming it is alive. Contract: `stack status` polls liveness only
# when the HTTP probe did not prove the gateway is serving, and a sandbox whose
# `liveness.state` is `exited` reports `health_state: unhealthy` whatever the
# HTTP class said (docs/agent-contract.md, "Hosted stacks on the read
# surfaces"). Bare `stack list` never probes, so its `readiness` is always
# `not_checked` — asserting that is asserting that it does not claim liveness
# it never checked.
#
# The kill is a control-plane terminate through the Modal SDK, by the recorded
# sandbox id. It is a deliberate fault injection, not an intervention.
# ---------------------------------------------------------------------------

PRIMARY_KILLED=0

kill_sandbox_out_of_band() { # kill_sandbox_out_of_band <sandbox_id>
  command -v uv >/dev/null 2>&1 || return 1
  GOLDEN_DOGFOOD_SANDBOX_ID=$1 run_capture kill-sandbox \
    uv run --quiet --with modal --python 3.12 python -c '
import os
import modal
sandbox_id = os.environ["GOLDEN_DOGFOOD_SANDBOX_ID"]
modal.Sandbox.from_id(sandbox_id).terminate()
print("terminated", sandbox_id)
'
  return "$LAST_EXIT"
}

phase_5() {
  local started waited state health code list_readiness
  item_begin
  if ! require_primary_stack; then
    item_check 5 prerequisite SKIPPED "$REQUIRE_REASON"
    item_end 5 ""
    return 0
  fi
  if [ -z "$PRIMARY_SANDBOX" ] || [ "$PRIMARY_SANDBOX" = null ]; then
    item_check 5 prerequisite SKIPPED "no recorded sandbox id to terminate"
    item_end 5 ""
    return 0
  fi

  # Read the diagnostic surface while the sandbox is still alive, so the
  # post-kill read below has something to be compared against.
  #
  # A remote `tail` runs *inside* the sandbox (ADR 0001 A5, "the cost, stated")
  # and cannot survive it, so this check used to demand a named failure after
  # the kill. repobox#250 is why it no longer does: the launch that died told
  # the operator to read `stack logs` for the supervisor output that ended at
  # the exit, and a failure there makes that suggestion unrunnable. The
  # sidecar now serves the `supervisor` source from the terminated sandbox's
  # own stdout and stderr, which outlive the task. What the check has always
  # actually been guarding is unchanged: an *empty* success is a lie either
  # way.
  run_repobox fail-logs-before stack logs supervisor --tail 200 --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"

  if ! kill_sandbox_out_of_band "$PRIMARY_SANDBOX"; then
    item_check 5 injection SKIPPED "could not terminate the sandbox out of band (uv/modal SDK unavailable, or terminate failed)"
    item_end 5 ""
    return 0
  fi
  PRIMARY_KILLED=1
  item_check 5 injection PASS "terminated the recorded sandbox through the Modal SDK"

  started=$(now_seconds)
  state=""
  while :; do
    run_repobox fail-status stack status --json --no-input \
      --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
    state=$(json_last_data "$LAST_STDOUT" | jq -r '.liveness.state // "absent"' 2>/dev/null || true)
    health=$(json_last_data "$LAST_STDOUT" |
      jq -r '[.bindings[]? | select(.kind == "code") | .health_state] | unique | join(",")' 2>/dev/null || true)
    waited=$(( $(now_seconds) - started ))
    [ "$state" = exited ] && break
    [ "$waited" -ge "$EXITED_BUDGET_SECONDS" ] && break
  done
  metric seconds_to_exited "$waited"

  if [ "$state" = exited ]; then
    item_check 5 status_flips_exited PASS "stack status reported liveness.state=exited after ${waited}s"
  else
    item_check 5 status_flips_exited FAIL "stack status still reported liveness.state=${state:-absent} after ${waited}s"
  fi
  if printf '%s' "$health" | grep -q 'unhealthy'; then
    item_check 5 health_state_unhealthy PASS "code bindings report health_state=$health, not starting"
  else
    item_check 5 health_state_unhealthy FAIL "code bindings report health_state=${health:-absent} for a corpse"
  fi

  run_repobox fail-logs-after stack logs supervisor --tail 50 --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
  code=$(json_error_code "$LAST_STDERR")
  post_kill_lines=$(jq -r 'select(.event == "hosted_log") | .data.line' <"$LAST_STDOUT" 2>/dev/null |
    wc -l | tr -d ' ')
  if [ "$LAST_EXIT" -eq 0 ] && [ "${post_kill_lines:-0}" -gt 0 ]; then
    item_check 5 logs_say_why PASS "post-kill stack logs served $post_kill_lines line(s) of the terminated sandbox's own output"
  elif [ "$LAST_EXIT" -eq 0 ]; then
    item_check 5 logs_say_why FAIL "post-kill stack logs exited 0 with no lines; an empty success says nothing about why the sandbox died"
  elif [ -n "$code" ]; then
    item_check 5 logs_say_why FAIL "post-kill stack logs failed with $code (exit $LAST_EXIT); repobox#250 requires the exited sandbox's supervisor output to be readable"
  else
    item_check 5 logs_say_why FAIL "post-kill stack logs exited $LAST_EXIT with no error code"
  fi

  run_repobox fail-list stack list --json --no-input \
    --repo "$PRIMARY_WORKTREE" --environment "$PRIMARY_ENV"
  list_readiness=$(json_last_data "$LAST_STDOUT" | jq -r '.runtime.readiness // "absent"' 2>/dev/null || true)
  if [ "$list_readiness" = not_checked ]; then
    item_check 5 no_unchecked_liveness PASS "bare stack list reports readiness=not_checked; it never probes and never claims"
  else
    item_check 5 no_unchecked_liveness FAIL "bare stack list reports readiness=$list_readiness without probing"
  fi

  item_end 5 "the sandbox died and every read surface said so within ${waited}s"
}

# ---------------------------------------------------------------------------
# Item 6 — disposal, orphan audit, and a provable reap
# ---------------------------------------------------------------------------

# Exact audit: for every sandbox this run created, ask the control plane
# whether its task is still running. `Sandbox.poll()` returns None while the
# task runs and the entrypoint's exit code once it has finished — the same
# question the readiness gate's liveness poll asks. Prints one line per id that
# is still alive. Never assumes; an audit that cannot run says so.
audit_modal_orphans() { # audit_modal_orphans <ids file> <out file>
  command -v uv >/dev/null 2>&1 || return 1
  GOLDEN_DOGFOOD_IDS_FILE=$1 GOLDEN_DOGFOOD_AUDIT_OUT=$2 run_capture audit-modal \
    uv run --quiet --with modal --python 3.12 python -c '
import os
import modal

ids = []
with open(os.environ["GOLDEN_DOGFOOD_IDS_FILE"], encoding="utf-8") as handle:
    for line in handle:
        line = line.strip()
        if line and line not in ids:
            ids.append(line)

alive = []
for sandbox_id in ids:
    try:
        if modal.Sandbox.from_id(sandbox_id).poll() is None:
            alive.append(sandbox_id)
    except Exception as exc:  # noqa: BLE001 - a gone sandbox is the good case
        message = str(exc).lower()
        if "not found" not in message and "notexist" not in message:
            raise

with open(os.environ["GOLDEN_DOGFOOD_AUDIT_OUT"], "w", encoding="utf-8") as handle:
    for sandbox_id in alive:
        handle.write(sandbox_id + "\n")
print("audited", len(ids), "sandboxes,", len(alive), "still running")
'
  return "$LAST_EXIT"
}

# Rewrites a launch record so its own expiry is in the past, after matching its
# contents. There is no CLI or environment lever for the sandbox TTL — it is
# the compile-time TTL_SECONDS (6h) handed to `Sandbox.create`, and ADR 0001 §9
# deliberately added no flag — so an abandoned stack cannot be given a tiny TTL
# and must instead be aged. `launched_at` moves with `expires_at` so both
# derivations of expiry agree.
plant_expired_record() { # plant_expired_record <record file>
  local file=$1 tmp
  tmp="$file.golden-dogfood.tmp"
  ( umask 077
    jq '.expires_at = (now - 60 | todate)
        | .launched_at = (now - 60 - (.ttl_seconds // 21600) | todate)' "$file" >"$tmp" )
  chmod 600 "$tmp"
  mv -f "$tmp" "$file"
}

phase_6a() {
  local environment sandbox release
  environment=$(env_name disp)
  push_phase_cleanup "teardown_stack disp '$PRIMARY_WORKTREE' '$environment'"
  stack_up disp-up "$PRIMARY_WORKTREE" "$environment"
  if [ "$LAST_EXIT" -ne 0 ]; then
    item_check 6 clean_teardown SKIPPED "$(launch_refusal_reason 'could not launch a disposal subject' "$PRIMARY_WORKTREE" "$LAST_STDERR")"
    return 0
  fi
  sandbox=$(event_field "$LAST_STDOUT" hosted_runtime '.sandbox_id')
  record_launched "$sandbox"

  stack_down disp-down "$PRIMARY_WORKTREE" "$environment"
  if [ "$LAST_EXIT" -ne 0 ]; then
    item_check 6 clean_teardown FAIL "stack down exited $LAST_EXIT with $(json_error_code "$LAST_STDERR"); --force was not permitted here"
    return 0
  fi
  # The clean `stack down` above *is* item 6's disposal, and it succeeded. The
  # registered teardown was the safety net for the paths that do not reach here.
  pop_phase_cleanup
  release=$(event_field "$LAST_STDOUT" hosted_checkout_lock '.release')
  if has_event "$LAST_STDOUT" hosted_sandbox_unreaped; then
    item_check 6 clean_teardown FAIL "stack down emitted hosted_sandbox_unreaped; the sandbox's death was not proven"
  elif [ "$release" = released ]; then
    item_check 6 clean_teardown PASS "stack down exited 0, checkout lock release=released, no hosted_sandbox_unreaped"
  else
    item_check 6 clean_teardown FAIL "checkout lock release=${release:-absent}, wanted released"
  fi
  if has_event "$LAST_STDOUT" hosted_record_deleted; then
    item_check 6 record_deleted PASS "hosted_record_deleted named launch $(event_field "$LAST_STDOUT" hosted_record_deleted '.launch_id')"
  else
    item_check 6 record_deleted FAIL "stack down emitted no hosted_record_deleted"
  fi
  if [ -z "$(find_record_files "$sandbox" "$environment")" ]; then
    item_check 6 record_absent PASS "no launch record on disk still names that sandbox"
  else
    item_check 6 record_absent FAIL "a launch record still names the torn-down sandbox"
  fi
}

phase_6_audit() {
  local ids="$RESULTS_DIR/launched-sandboxes.txt"
  local out="$RESULTS_DIR/modal-orphan-audit.txt" alive branches
  if [ ! -s "$ids" ]; then
    item_check 6 modal_orphans SKIPPED "no sandbox ids recorded, so there is nothing to audit"
  elif audit_modal_orphans "$ids" "$out"; then
    # `grep -c` on an empty file prints `0` and *exits 1*, so `|| printf 0`
    # appended a second zero and `alive` became the two-line string "0\n0".
    # `[ "$alive" -eq 0 ]` then died with "integer expression expected" and the
    # else branch fired: the clean, zero-orphan path reported FAIL, every time.
    alive=$(grep -c . "$out" 2>/dev/null || true)
    [ -n "$alive" ] || alive=0
    if [ "$alive" -eq 0 ]; then
      item_check 6 modal_orphans PASS "control plane reports every sandbox this run created has finished"
    else
      item_check 6 modal_orphans FAIL "$alive sandboxes this run created are still running"
    fi
  else
    item_check 6 modal_orphans SKIPPED "the Modal audit could not run; orphan freedom is unproven, not proven"
  fi

  if env_present REPOBOX_XATA_API_KEY || env_present XATA_API_KEY; then
    run_repobox audit-xata stack list --remote --json --no-input --repo "$PRIMARY_WORKTREE"
    if [ "$LAST_EXIT" -ne 0 ]; then
      item_check 6 xata_orphans SKIPPED "stack list --remote failed with $(json_error_code "$LAST_STDERR"); orphan freedom is unproven"
    else
      branches=$(jq -r '.data.branches[]?.name // empty' <"$LAST_STDOUT" 2>/dev/null |
        grep -c -- "$ENV_PREFIX" || true)
      [ -n "$branches" ] || branches=0
      if [ "$branches" -eq 0 ]; then
        item_check 6 xata_orphans PASS "no remote branch names carry this run's env prefix"
      else
        item_check 6 xata_orphans FAIL "$branches remote branches still carry this run's env prefix"
      fi
    fi
  else
    item_check 6 xata_orphans SKIPPED "no Xata control-plane key by name; a clean audit cannot be claimed without one"
  fi
}

phase_6_reap() {
  local environment sandbox launch_id record files xata_candidates planned
  if [ "$FEATURE_HOSTED_REAP" = unknown ]; then
    probe_hosted_reap
  fi
  if [ "$FEATURE_HOSTED_REAP" != present ]; then
    item_check 6 reap SKIPPED "$FEATURE_HOSTED_REAP_WHY"
    return 0
  fi

  environment=$(env_name reap)
  push_phase_cleanup "teardown_stack reap '$PRIMARY_WORKTREE' '$environment'"
  stack_up reap-up "$PRIMARY_WORKTREE" "$environment"
  if [ "$LAST_EXIT" -ne 0 ]; then
    item_check 6 reap SKIPPED "$(launch_refusal_reason 'could not launch a reap subject' "$PRIMARY_WORKTREE" "$LAST_STDERR")"
    return 0
  fi
  sandbox=$(event_field "$LAST_STDOUT" hosted_runtime '.sandbox_id')
  launch_id=$(event_field "$LAST_STDOUT" hosted_record_written '.launch_id')
  record_launched "$sandbox"

  files=$(find_record_files "$sandbox" "$environment")
  if [ -z "$files" ]; then
    item_check 6 reap FAIL "no launch record on disk matches the sandbox just launched"
    return 0
  fi
  while IFS= read -r record; do
    [ -n "$record" ] || continue
    plant_expired_record "$record"
  done <<EOF
$files
EOF
  item_check 6 reap_planted PASS "aged $(printf '%s\n' "$files" | grep -c .) record(s) for launch ${launch_id:-unknown} past their own TTL"

  run_repobox reap-dry stack prune --older-than "$PRUNE_OLDER_THAN" --dry-run --json --no-input \
    --repo "$PRIMARY_WORKTREE"
  planned=$(jq -r --arg s "$sandbox" \
    'select(.event == "hosted_reap_planned") | select(.data.sandbox_id == $s) | .data.sandbox_id' \
    <"$LAST_STDOUT" 2>/dev/null | head -1 || true)
  if [ "$planned" != "$sandbox" ]; then
    item_check 6 reap SKIPPED "prune --dry-run did not plan the aged record; nothing destructive was run"
    return 0
  fi
  item_check 6 reap_planned PASS "prune --dry-run emitted hosted_reap_planned for the aged launch"

  # Refuse the destructive half while prune's Xata side names any candidate. The
  # Xata half sweeps identity-stamped sandbox branches on the configured target
  # — including branches this run never created — and an acceptance gate does
  # not delete other people's branches to prove its own point.
  #
  # Read from the one place a dry run actually says it: the `stack prune`
  # one-shot envelope's `branches`, where each `RemoteBranchRow` carries `name`
  # and `selected`. The `prune_rejected`/`prune_selected` *stream* events exist
  # only on a non-dry run, so a guard reading those counted zero on every dry
  # run there has ever been — a documented safety guard that could not fire,
  # gating a destructive sweep.
  xata_candidates=$(jq -r 'select(has("data")) | .data.branches[]? | select(.selected == true) | .name' \
    <"$LAST_STDOUT" 2>/dev/null | grep -c . || true)
  [ -n "$xata_candidates" ] || xata_candidates=0
  if [ "$xata_candidates" -gt 0 ]; then
    item_check 6 reap SKIPPED \
      "prune --dry-run selected $xata_candidates Xata branch(es) at --older-than $PRUNE_OLDER_THAN; refusing to run the destructive half"
    return 0
  fi
  item_check 6 reap_blast_radius PASS "prune --dry-run selected zero Xata branches at --older-than $PRUNE_OLDER_THAN, so --yes touches only the hosted half"

  run_repobox reap-yes stack prune --older-than "$PRUNE_OLDER_THAN" --yes --json --no-input \
    --repo "$PRIMARY_WORKTREE"
  if [ "$LAST_EXIT" -ne 0 ]; then
    item_check 6 reap FAIL "stack prune --yes exited $LAST_EXIT with $(json_error_code "$LAST_STDERR")"
    return 0
  fi
  if jq -e --arg s "$sandbox" 'select(.event == "hosted_reaped") | select(.data.sandbox_id == $s)' \
    <"$LAST_STDOUT" >/dev/null 2>&1; then
    item_check 6 reap PASS "prune emitted hosted_reaped for the abandoned launch"
  else
    item_check 6 reap FAIL "prune ran but emitted no hosted_reaped for the abandoned launch"
  fi
  if [ -z "$(find_record_files "$sandbox" "$environment")" ]; then
    item_check 6 reap_record_absent PASS "the reaped launch's record is gone from disk"
  else
    item_check 6 reap_record_absent FAIL "the reaped launch's record is still on disk"
  fi
}

phase_6() {
  item_begin
  if [ "${#WORKTREES[@]}" -lt 1 ]; then
    item_check 6 prerequisite SKIPPED "no worktree"
    item_end 6 ""
    return 0
  fi
  # The primary is torn down before the audit so that "zero orphans" covers
  # every sandbox this run created, including the one item 5 killed.
  if [ "$PRIMARY_LIVE" -eq 1 ]; then
    if [ "$PRIMARY_KILLED" -eq 1 ]; then
      note "tearing down the primary, which item 5 killed out of band; --force here is expected, not a defect"
    fi
    drain_primary_teardown
  fi
  phase_6a
  drain_phase_cleanup
  phase_6_reap
  drain_phase_cleanup
  phase_6_audit
  item_end 6 "clean release, zero audited orphans, and an abandoned stack provably reaped"
}

# ---------------------------------------------------------------------------
# Item 7 — docs truthfulness at the current pin
#
# The adoption standard owns the conformance check, so this runs the standard's
# own smoke rather than a paraphrase of it: the fenced block is extracted from
# docs/adoption-standard.md in this checkout and executed with `sh`. That way a
# standard bump cannot leave a stale copy here passing docs the standard would
# now reject.
#
# What this proves and what it delegates is stated in docs/golden-dogfood.md:
# the script runs the smoke, the pin identity check, §3's designated first
# command, and the UNTESTED count in §3. Re-executing every §3 block is the
# runbook's agent half.
# ---------------------------------------------------------------------------

extract_adoption_smoke() { # extract_adoption_smoke <out file>
  local standard="$REPOBOX_ROOT/docs/adoption-standard.md"
  [ -f "$standard" ] || return 1
  awk '
    /^The smoke checks the stamp/ { armed = 1 }
    armed && /^```sh$/ && !inside { inside = 1; next }
    inside && /^```$/ { exit }
    inside { print }
  ' "$standard" >"$1"
  [ "$(grep -c . "$1")" -ge 10 ]
}

resolve_adoption_doc() {
  local candidate
  if [ -n "$ADOPTION_DOC" ]; then
    case "$ADOPTION_DOC" in
      /*) printf '%s' "$ADOPTION_DOC" ;;
      *) printf '%s/%s' "$PRIMARY_WORKTREE" "$ADOPTION_DOC" ;;
    esac
    return 0
  fi
  for candidate in \
    "$PRIMARY_WORKTREE/TESTING-WITH-REPOBOX.md" \
    "$PRIMARY_WORKTREE/docs/how-to/testing-with-repobox.md"; do
    if [ -f "$candidate" ]; then
      printf '%s' "$candidate"
      return 0
    fi
  done
  return 1
}

phase_7() {
  local doc smoke ref untested_3 untested_all
  item_begin

  if ! doc=$(resolve_adoption_doc); then
    item_check 7 doc_present FAIL "no adoption doc found in the primary worktree; every adopting repo ships one"
    item_end 7 ""
    return 0
  fi
  item_check 7 doc_present PASS "adoption doc at ${doc#"$PRIMARY_WORKTREE"/}"

  smoke="$RESULTS_DIR/capture/adoption-smoke.sh"
  mkdir -p "$RESULTS_DIR/capture"
  if extract_adoption_smoke "$smoke"; then
    run_capture adoption-smoke sh "$smoke" "$doc"
    if [ "$LAST_EXIT" -eq 0 ]; then
      item_check 7 adoption_smoke PASS "the standard's own smoke reports conformance"
    else
      item_check 7 adoption_smoke FAIL "adoption smoke exited $LAST_EXIT: $(oneline "$(head -3 "$LAST_STDOUT")")"
    fi
  else
    item_check 7 adoption_smoke SKIPPED "could not extract the smoke from docs/adoption-standard.md"
  fi

  ref=$(sed -n 's/^<!-- repobox-ref: \([0-9a-f]\{40\}\) -->$/\1/p' "$doc" | head -1)
  if [ -z "$PIN_SHA" ]; then
    item_check 7 pin_identity FAIL "the consuming repo commits no .repobox-pin"
  elif [ -z "$ref" ]; then
    # Not the same defect as a disagreeing stamp, and saying so sends the reader
    # to add a stamp rather than to hunt for a mismatch that does not exist.
    item_check 7 pin_identity FAIL "the adoption doc carries no <!-- repobox-ref: … --> stamp to compare against .repobox-pin ${PIN_SHA:0:12}"
  elif [ "$ref" != "$PIN_SHA" ]; then
    item_check 7 pin_identity FAIL "the doc's repobox-ref ${ref:0:12} and .repobox-pin ${PIN_SHA:0:12} name different commits"
  else
    item_check 7 pin_identity PASS "doc stamp and .repobox-pin agree on ${PIN_SHA:0:12}"
  fi

  if [ -z "$BINARY_SHA" ]; then
    item_check 7 binary_is_the_pin SKIPPED "this binary reports no compile-time git sha"
  elif [ -z "$PIN_SHA" ]; then
    item_check 7 binary_is_the_pin SKIPPED "no pin to compare the binary against"
  elif [ "${PIN_SHA:0:${#BINARY_SHA}}" = "$BINARY_SHA" ]; then
    item_check 7 binary_is_the_pin PASS "binary $BINARY_SHA is the pinned ref"
  else
    item_check 7 binary_is_the_pin FAIL "binary $BINARY_SHA is not the pinned ${PIN_SHA:0:12}; every claim below was measured on a different build"
  fi

  untested_3=$(awk '/^## 3\./ { inside = 1; next } /^## 4\./ { inside = 0 } inside && /^> UNTESTED against/ { count++ } END { print count + 0 }' "$doc")
  untested_all=$(grep -c '^> UNTESTED against' "$doc" || true)
  [ -n "$untested_all" ] || untested_all=0
  if [ "$untested_3" -eq 0 ]; then
    item_check 7 no_untested_happy_path PASS "zero UNTESTED markers in §3 ($untested_all elsewhere in the doc, which T1 allows)"
  else
    item_check 7 no_untested_happy_path FAIL "$untested_3 UNTESTED markers inside §3, the happy path"
  fi

  run_repobox docs-discovery agent-context --json --no-input --repo "$PRIMARY_WORKTREE"
  if [ "$LAST_EXIT" -eq 0 ]; then
    item_check 7 discovery_command PASS "§3's designated first command exited 0 and returned one envelope"
  else
    item_check 7 discovery_command FAIL "agent-context exited $LAST_EXIT with $(json_error_code "$LAST_STDERR")"
  fi

  item_end 7 "the adoption doc conforms, names this build, and its happy path carries no UNTESTED marker"
}

# ---------------------------------------------------------------------------
# Item 8 — the gate itself: committed, repeatable, and self-tested
#
# Offline. Proves the machinery the other seven items depend on: the verdict
# grammar is stable and grep-able, the leak scanner catches every shape it
# claims to and does not cry wolf on the entropy rule's documented collateral,
# and the --dry-run path validates a worktree without executing anything.
#
# The fixtures live in a temp directory, never in the results directory and
# never in the repository: a committed fixture full of credential-shaped
# strings is a secret scanner's false positive forever, and a fixture inside
# the results directory would make the run's own leak scan fail by design.
# ---------------------------------------------------------------------------

selftest_fail() {
  printf 'SELFTEST FAIL: %s\n' "$1"
  SELFTEST_FAILURES=$((SELFTEST_FAILURES + 1))
}

selftest_ok() { printf 'SELFTEST ok: %s\n' "$1"; }

# A leg that did not run is not a leg that passed. The self-test used to print
# its skip and still report "all checks passed", so `--self-test` on a machine
# with no built binary was a green that never exercised the argument or
# preflight path — and item 8 recorded that green as PASS.
selftest_skip() {
  printf 'SELFTEST skip: %s\n' "$1"
  SELFTEST_SKIPS=$((SELFTEST_SKIPS + 1))
}

self_test() {
  local tmp fixtures report rule
  SELFTEST_FAILURES=0
  SELFTEST_SKIPS=0
  require_tool jq
  require_tool awk
  tmp=$(mktemp -d)
  SELFTEST_TMP=$tmp
  # Register with the run's cleanup stack rather than replacing the EXIT trap:
  # stealing it here would disarm the teardown every other phase depends on.
  push_run_cleanup "rm -rf '$SELFTEST_TMP'"
  fixtures="$tmp/fixtures"
  RESULTS_DIR="$tmp/results"
  mkdir -p "$fixtures" "$RESULTS_DIR"

  # --- verdict grammar ---------------------------------------------------
  VERDICT_FILE="$tmp/verdicts.txt"
  METRIC_FILE="$tmp/metrics.tsv"
  : >"$VERDICT_FILE"
  verdict 1 PASS "one line
with a newline	and a tab"
  check 2 authed_round_trip SKIPPED "no secret"
  record_command_to_ready 187 0 200 /dev/null
  if [ "$(grep -c '^ITEM=[1-8] VERDICT=\(PASS\|FAIL\|SKIPPED\) EVIDENCE=' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "verdict line matches the documented grammar"
  else
    selftest_fail "verdict line does not match ^ITEM=<n> VERDICT=<v> EVIDENCE=<one line>"
  fi
  if [ "$(grep -c '^CHECK ITEM=2 NAME=authed_round_trip VERDICT=SKIPPED EVIDENCE=' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "check line matches the documented grammar"
  else
    selftest_fail "check line does not match its grammar"
  fi
  if [ "$(grep -c '^METRIC NAME=command_to_ready_seconds VALUE=187$' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "metric line matches the documented grammar"
  else
    selftest_fail "metric line does not match its grammar"
  fi
  if [ "$(grep -c . "$VERDICT_FILE")" -eq 3 ]; then
    selftest_ok "an evidence string carrying a newline and a tab still occupies exactly one line"
  else
    selftest_fail "evidence flattening did not hold the line count at 3"
  fi

  # --- a launch that never observed a 200 records no number ---------------
  #
  # #251: item 1's launch died with `hosted_sandbox_exited` after 76 s and no
  # observed 200, and metrics.tsv recorded `command_to_ready_seconds = 76`. An
  # orchestrator reading `76 <= 300` off the file alone concludes the stack came
  # up fast. This feeds the real capture shape — a JSON error envelope on
  # stderr, exactly what `stack up` writes — through the same function phase 1
  # calls, and asserts the recorded value is not a number.
  printf 'launching hosted sandbox\n' >"$fixtures/failed-launch.stderr"
  printf '{"ok":false,"error":{"code":"hosted_sandbox_exited","message":"the sandbox exited before readiness","suggestion":"repobox stack logs supervisor"}}\n' \
    >>"$fixtures/failed-launch.stderr"
  record_command_to_ready 76 1 "" "$fixtures/failed-launch.stderr"
  record_command_to_ready 76 0 000 "$fixtures/failed-launch.stderr"
  local ready_values
  ready_values=$(awk -F'\t' '$1 == "command_to_ready_seconds" { print $2 }' "$METRIC_FILE")
  if [ "$(printf '%s\n' "$ready_values" | grep -c '^n/a$')" -eq 2 ]; then
    selftest_ok "a launch that observed no 200 records command_to_ready_seconds as n/a, both when the launch failed and when it exited 0 without a 200"
  else
    printf 'SELFTEST detail: recorded values were:\n'; printf '%s\n' "$ready_values" | sed 's/^/  /'
    selftest_fail "a launch that observed no 200 did not record command_to_ready_seconds as n/a"
  fi
  if [ "$(printf '%s\n' "$ready_values" | grep -c '^[0-9][0-9]*$')" -eq 1 ]; then
    selftest_ok "only the launch that observed a 200 recorded a numeric command_to_ready_seconds"
  else
    selftest_fail "an unready launch wrote a numeric command_to_ready_seconds into metrics.tsv"
  fi
  if [ "$(grep -c '^METRIC NAME=command_to_ready_seconds VALUE=n/a DETAIL=.*hosted_sandbox_exited' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "the n/a metric carries the launch's error code beside it"
  else
    selftest_fail "the n/a metric did not name the failure's error code"
  fi
  if [ "$(awk -F'\t' '$1 == "command_to_ready_seconds" && $2 == "n/a" && $3 ~ /hosted_sandbox_exited/' "$METRIC_FILE" | grep -c .)" -eq 1 ]; then
    selftest_ok "metrics.tsv carries the failure code in a third column beside the n/a value"
  else
    selftest_fail "metrics.tsv lost the failure code beside the n/a value"
  fi

  # --- a failed phase drains its own teardown before the next subject ------
  #
  # #253: after item 1's launch failed, this script ran `--launch-if-needed`,
  # item 6's disposal subject and item 6's reap subject against the same
  # worktree, and only then the primary's registered teardown — so four items
  # were SKIPPED on `hosted_checkout_lock_held` refusals the run created for
  # itself. The binary is swapped for a recorder here rather than the functions
  # being stubbed, so the real `teardown_stack` path runs and the argv it sends
  # is part of what this asserts.
  local calls="$tmp/contract-calls.txt"
  : >"$calls"
  printf '#!/bin/sh\nprintf "%%s\\n" "$*" >>"%s"\nexit 0\n' "$calls" >"$tmp/recorder"
  chmod 700 "$tmp/recorder"
  local saved_binary=${BINARY:-} saved_env=$PRIMARY_ENV saved_cmd=$PRIMARY_TEARDOWN_CMD saved_live=$PRIMARY_LIVE
  local registrations_before=${#RUN_CLEANUP[@]}
  BINARY=$tmp/recorder
  PRIMARY_ENV=gd-selftest-primary
  PRIMARY_TEARDOWN_CMD=""
  register_primary_teardown
  printf 'launch-failed\n' >>"$calls"
  drain_primary_teardown
  printf 'next-subject\n' >>"$calls"
  local registrations_after=${#RUN_CLEANUP[@]}
  BINARY=$saved_binary
  PRIMARY_ENV=$saved_env
  PRIMARY_TEARDOWN_CMD=$saved_cmd
  PRIMARY_LIVE=$saved_live
  if [ "$(awk 'NR == 1 { print } NR == 2 && /^stack down .*--environment gd-selftest-primary$/ { print "teardown" } NR == 3 { print }' "$calls" | tr '\n' ' ')" \
     = 'launch-failed teardown next-subject ' ]; then
    selftest_ok "a failed launch drains the primary's teardown, by (worktree, environment) identity, before the next subject touches the worktree"
  else
    printf 'SELFTEST detail: recorded calls were:\n'; sed 's/^/  /' "$calls"
    selftest_fail "the primary's teardown did not run between the failed launch and the next subject"
  fi
  if [ "$registrations_after" -eq "$registrations_before" ]; then
    selftest_ok "the drained teardown is no longer registered, so the run-scoped drain will not run stack down against a released stack"
  else
    selftest_fail "the drained teardown is still registered and would run a second time at exit"
  fi

  # --- a SKIPPED reason names who holds the checkout ----------------------
  #
  # The refusal itself is the authority on who holds the lock now: the binary
  # writes the owning environment into the message, and what this run recorded
  # is only a memory of who held it a moment ago. So the fixtures below cover
  # three shapes — the lock naming a subject of ours whose teardown was refused,
  # the lock naming somebody else entirely, and a lock body too damaged to name
  # anyone — plus the memory being dropped once that environment does tear down.
  local tick='`'
  printf '{"ok":false,"error":{"code":"hosted_checkout_lock_held","message":"another hosted Modal launch for environment %sgd-selftest-primary%s already holds the checkout lock for this worktree (/tmp/example.lock). Run %srepobox stack down --environment gd-selftest-primary --force%s to release it.","suggestion":"repobox stack down --force"}}\n' \
    "$tick" "$tick" "$tick" "$tick" >"$fixtures/lock-held.stderr"
  printf '{"ok":false,"error":{"code":"hosted_checkout_lock_held","message":"another hosted Modal launch for environment %ssomebody-else%s already holds the checkout lock for this worktree (/tmp/example.lock).","suggestion":"repobox stack down --force"}}\n' \
    "$tick" "$tick" >"$fixtures/lock-held-other.stderr"
  printf '{"ok":false,"error":{"code":"hosted_checkout_lock_held","message":"another hosted Modal launch whose owning environment could not be read already holds the checkout lock for this worktree (/tmp/example.lock).","suggestion":"repobox stack down --force"}}\n' \
    >"$fixtures/lock-held-anonymous.stderr"
  if [ "$(lock_owner_environment "$fixtures/lock-held.stderr")" = gd-selftest-primary ] &&
     [ -z "$(lock_owner_environment "$fixtures/lock-held-anonymous.stderr")" ]; then
    selftest_ok "the owning environment is read out of the refusal the binary writes, and an unreadable lock body names nobody"
  else
    selftest_fail "the owning environment was not read correctly out of a hosted_checkout_lock_held refusal"
  fi
  local contract_refusal own_refusal other_refusal anonymous_refusal released_refusal
  HELD_CHECKOUTS=()
  contract_refusal=$(launch_refusal_reason 'could not launch a disposal subject' "$tmp/wt" "$fixtures/failed-launch.stderr")
  HELD_CHECKOUTS+=("$tmp/wt${HELD_SEP}gd-selftest-primary${HELD_SEP}stack_not_running")
  own_refusal=$(launch_refusal_reason 'could not launch a disposal subject' "$tmp/wt" "$fixtures/lock-held.stderr")
  other_refusal=$(launch_refusal_reason 'could not launch a disposal subject' "$tmp/wt" "$fixtures/lock-held-other.stderr")
  anonymous_refusal=$(launch_refusal_reason 'could not launch a disposal subject' "$tmp/wt" "$fixtures/lock-held-anonymous.stderr")
  # The lock names the environment whose teardown was refused *first*, while a
  # later one of ours has since been refused too. Looking up the most recent
  # refusal instead of the one the lock names reported this as somebody else's
  # lock — which is exactly what item 6's reap subject saw end to end.
  HELD_CHECKOUTS+=("$tmp/wt${HELD_SEP}gd-selftest-disp${HELD_SEP}stack_not_running")
  local older_refusal
  older_refusal=$(launch_refusal_reason 'could not launch a reap subject' "$tmp/wt" "$fixtures/lock-held.stderr")
  release_checkout_hold "$tmp/wt" gd-selftest-primary
  released_refusal=$(launch_refusal_reason 'could not launch a disposal subject' "$tmp/wt" "$fixtures/lock-held.stderr")
  HELD_CHECKOUTS=()
  case "$other_refusal" in
    *somebody-else*'not an environment this run failed to tear down'*)
      case "$other_refusal" in
        *gd-selftest-primary*) selftest_fail "a lock held by another environment was blamed on one of ours" ;;
        *) selftest_ok "a lock naming an environment this run did not fail to tear down is reported as the lock names it" ;;
      esac ;;
    *) printf 'SELFTEST detail: %s\n' "$other_refusal"
       selftest_fail "a lock held by another environment was not reported as such" ;;
  esac
  case "$older_refusal" in
    *gd-selftest-primary*'earlier subject of this run'*stack_not_running*)
      selftest_ok "the lock's named owner is recognised as ours even when a later subject of the run was refused after it" ;;
    *) printf 'SELFTEST detail: %s\n' "$older_refusal"
       selftest_fail "the lock's named owner was checked against the most recent refusal instead of against itself" ;;
  esac
  case "$anonymous_refusal" in
    *'naming no owning environment'*gd-selftest-primary*'may be the holder'*)
      selftest_ok "an unreadable lock body is reported as a hedge naming our last refused teardown, not as a fact" ;;
    *) printf 'SELFTEST detail: %s\n' "$anonymous_refusal"
       selftest_fail "an unreadable lock body was not reported honestly" ;;
  esac
  case "$released_refusal" in
    *gd-selftest-primary*'earlier subject of this run'*)
      printf 'SELFTEST detail: %s\n' "$released_refusal"
      selftest_fail "a hold survived the teardown that released it, so a later refusal was blamed on an environment that had let go" ;;
    *) selftest_ok "a recorded hold is forgotten once that environment tears down, so a later refusal is not blamed on it" ;;
  esac
  case "$contract_refusal" in
    *'the contract refused it with hosted_sandbox_exited'*)
      case "$contract_refusal" in
        *checkout*) selftest_fail "a refusal that was not a lock refusal was reported as one" ;;
        *) selftest_ok "a refusal that is not about the checkout lock reads as a plain contract refusal naming its code" ;;
      esac ;;
    *) printf 'SELFTEST detail: %s\n' "$contract_refusal"
       selftest_fail "a contract refusal did not name the error code the contract returned" ;;
  esac
  case "$own_refusal" in
    *gd-selftest-primary*'earlier subject of this run'*stack_not_running*)
      selftest_ok "a lock naming a subject of this run whose teardown was refused says so, with both environments' codes" ;;
    *) printf 'SELFTEST detail: %s\n' "$own_refusal"
       selftest_fail "a refusal this run created for itself was reported as a contract refusal" ;;
  esac

  # --- a capture is parsed as JSON, whatever shape the command printed ------
  #
  # `stack up` streams one object per line; the one-shot reads pretty-print a
  # single envelope across many lines. A line-by-line reader extracts nothing
  # from the second shape, and run B's item 2, item 4 and item 5 failures were
  # all that emptiness reported as fact. Both shapes carry the same values here.
  printf '{"event":"hosted_runtime","data":{"sandbox_id":"sb-jsonl"}}\n' >"$fixtures/stream.jsonl"
  printf '{"schema_version":1,"command":"stack up","data":{"runtime":{"readiness":"ready","sandbox_id":"sb-jsonl"}}}\n' \
    >>"$fixtures/stream.jsonl"
  printf '{\n  "schema_version": 1,\n  "command": "stack status",\n  "data": {\n    "bindings": [\n      {\n        "kind": "code",\n        "health_state": "healthy"\n      }\n    ],\n    "liveness": {\n      "state": "exited"\n    },\n    "runtime": {\n      "readiness": "not_checked",\n      "sandbox_id": "sb-pretty",\n      "gateway_url": "https://example.invalid"\n    }\n  }\n}\n' \
    >"$fixtures/pretty.json"
  local pretty_state stream_readiness pretty_health
  pretty_state=$(json_last_data "$fixtures/pretty.json" | jq -r '.liveness.state // "absent"' 2>/dev/null || true)
  pretty_health=$(json_last_data "$fixtures/pretty.json" |
    jq -r '[.bindings[]? | select(.kind == "code") | .health_state] | unique | join(",")' 2>/dev/null || true)
  stream_readiness=$(json_last_data "$fixtures/stream.jsonl" | jq -r '.runtime.readiness // "absent"' 2>/dev/null || true)
  if [ "$pretty_state" = exited ] && [ "$pretty_health" = healthy ]; then
    selftest_ok "a pretty-printed one-shot envelope is parsed, so its fields do not read as absent"
  else
    selftest_fail "a pretty-printed envelope yielded liveness=${pretty_state:-nothing} health=${pretty_health:-nothing}"
  fi
  if [ "$stream_readiness" = ready ]; then
    selftest_ok "a JSONL stream still yields its last data envelope"
  else
    selftest_fail "a JSONL stream yielded readiness=${stream_readiness:-nothing}"
  fi
  printf '{\n  "schema_version": 1,\n  "error": {\n    "kind": "usage",\n    "code": "cli_usage_error"\n  }\n}\n' >"$fixtures/pretty-error.stderr"
  if [ "$(json_error_code "$fixtures/pretty-error.stderr")" = cli_usage_error ] &&
     [ "$(json_error_code "$fixtures/failed-launch.stderr")" = hosted_sandbox_exited ]; then
    selftest_ok "an error code is read out of both a pretty-printed envelope and a compact one alongside diagnostics"
  else
    selftest_fail "an error code was not read out of both envelope shapes"
  fi

  # --- an unreadable id is not a match, and not crosstalk either -----------
  if [ "$(sandbox_match_class '' '')" = unreadable ] &&
     [ "$(sandbox_match_class sb-1 '')" = unreadable ] &&
     [ "$(sandbox_match_class sb-1 null)" = unreadable ] &&
     [ "$(sandbox_match_class sb-1 sb-1)" = match ] &&
     [ "$(sandbox_match_class sb-1 sb-2)" = mismatch ]; then
    selftest_ok "two ids that could not be read are reported as unreadable, never as a match and never as crosstalk"
  else
    selftest_fail "the sandbox id comparison treats an unreadable extraction as an answer"
  fi

  # --- a follow that honoured SIGINT is not a follow that ignored it -------
  #
  # `--follow` has no call deadline, so the interrupt is ours and GNU timeout
  # answers 124 whenever it had to signal. The closing event is what separates
  # a clean shutdown from an ignored signal.
  printf '{"event":"hosted_log","data":{"line":"[supervisor] one\\n[redacted: credential]\\n[supervisor] two","source":"supervisor"}}\n' \
    >"$fixtures/follow-clean.jsonl"
  printf '{"event":"hosted_log_eof","data":{"reason":"interrupted","lines":1,"stream_errors":0}}\n' \
    >>"$fixtures/follow-clean.jsonl"
  head -1 "$fixtures/follow-clean.jsonl" >"$fixtures/follow-ignored.jsonl"
  # A stream that closed, but lost data on the way.
  printf '{"event":"hosted_log","data":{"line":"[supervisor] one","source":"supervisor"}}\n' \
    >"$fixtures/follow-errors.jsonl"
  printf '{"event":"hosted_log_eof","data":{"reason":"interrupted","lines":1,"stream_errors":2}}\n' \
    >>"$fixtures/follow-errors.jsonl"
  # A stream that said nothing: one hosted_log carrying an empty payload, which
  # splits into exactly one blank line.
  printf '{"event":"hosted_log","data":{"line":"","source":"supervisor"}}\n' \
    >"$fixtures/follow-empty.jsonl"
  printf '{"event":"hosted_log_eof","data":{"reason":"interrupted","lines":1,"stream_errors":0}}\n' \
    >>"$fixtures/follow-empty.jsonl"
  : >"$fixtures/follow.stderr"
  VERDICT_FILE="$tmp/follow-verdicts.txt"
  : >"$VERDICT_FILE"
  check_logs_follow 124 "$fixtures/follow-clean.jsonl" "$fixtures/follow.stderr"
  check_logs_follow 124 "$fixtures/follow-ignored.jsonl" "$fixtures/follow.stderr"
  if [ "$(grep -c '^CHECK ITEM=2 NAME=logs_follow VERDICT=PASS' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "exit 124 with hosted_log_eof reason=interrupted and no stream errors is a clean interrupt, not a failure"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "a follow that shut down cleanly on SIGINT was failed for timeout's 124"
  fi
  if [ "$(grep -c 'did not exit on SIGINT' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "exit 124 with no hosted_log_eof is failed as an ignored SIGINT, in those words"
  else
    selftest_fail "a follow that ignored SIGINT was not failed as such"
  fi
  if grep -q 'NAME=logs_follow VERDICT=PASS EVIDENCE=2 diagnostic' "$VERDICT_FILE"; then
    selftest_ok "surviving lines are counted inside the event payload, so one hosted_log carrying three lines is not one line"
  else
    printf 'SELFTEST detail:\n'; grep 'logs_follow' "$VERDICT_FILE" | sed 's/^/  /'
    selftest_fail "the surviving-line count counted events instead of lines"
  fi
  # The closing event is mandatory however the stream ended, and a stream that
  # lost data did not deliver what it claims to have delivered.
  : >"$VERDICT_FILE"
  check_logs_follow 0 "$fixtures/follow-ignored.jsonl" "$fixtures/follow.stderr"
  check_logs_follow 124 "$fixtures/follow-errors.jsonl" "$fixtures/follow.stderr"
  check_logs_follow 124 "$fixtures/follow-empty.jsonl" "$fixtures/follow.stderr"
  if [ "$(grep -c 'NAME=logs_follow VERDICT=FAIL' "$VERDICT_FILE")" -eq 3 ]; then
    selftest_ok "a stream that exited 0 without closing, one that reported stream errors, and one that carried no diagnostic line all fail"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "a follow that closed badly, lost data or said nothing was allowed to pass"
  fi
  if grep -q 'exited 0 with no hosted_log_eof' "$VERDICT_FILE" &&
     grep -q 'stream_errors=2' "$VERDICT_FILE" &&
     grep -q 'redacted but not diagnostic' "$VERDICT_FILE"; then
    selftest_ok "each of those three failures says which one it was"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "the three follow failures are not distinguishable from their evidence"
  fi

  # --- the pre-#255 fallback names the environment, or says it cannot ------
  #
  # #268: dropping `--environment` is not enough on a binary that predates the
  # flag, because the resolver then falls through to the git branch and these
  # worktrees sit at a detached HEAD. The fallback sets `REPOBOX_ENV`, and the
  # tell for a binary that predates that too is whose environment the refusal
  # is about: ours means it was read, `detached-<sha>` means it was not.
  printf '{"schema_version":1,"error":{"code":"stack_not_running","message":"no running stack for environment gd-selftest-primary","suggestion":"repobox stack up"}}\n' \
    >"$fixtures/url-not-running.stderr"
  printf '{"schema_version":1,"error":{"code":"stack_not_running","message":"no hosted record under workspaces/w-1/detached-97bad7560aa6-9f2c/hosted/modal","suggestion":"repobox stack up"}}\n' \
    >"$fixtures/url-detached.stderr"
  printf '{"schema_version":1,"error":{"code":"hosted_sidecar_failed","message":"the Modal sidecar failed"}}\n' \
    >"$fixtures/url-sidecar.stderr"
  if [ "$(url_fallback_class 0 "$fixtures/url-detached.stderr" gd-selftest-primary)" = answered ] &&
     [ "$(url_fallback_class 3 "$fixtures/url-detached.stderr" gd-selftest-primary)" = env_ignored ] &&
     [ "$(url_fallback_class 3 "$fixtures/url-not-running.stderr" gd-selftest-primary)" = refused ] &&
     [ "$(url_fallback_class 1 "$fixtures/url-sidecar.stderr" gd-selftest-primary)" = refused ]; then
    selftest_ok "a fallback refused about a detached-HEAD environment is told apart from one refused about the environment the gate asked for"
  else
    selftest_fail "the pre-#255 fallback cannot tell a binary that ignored REPOBOX_ENV from one that answered about our own environment"
  fi

  # --- and the fallback really does carry it, end to end -------------------
  #
  # Classifying a handcrafted stderr proves the decision, not the invocation.
  # This runs the gate's own `--phase 2` in a subprocess against a binary that
  # predates both features and records what it was handed, so a regression that
  # dropped `REPOBOX_ENV` from the retry, or leaked it onto every other child,
  # fails here rather than on the next hosted run. The recorder's log path
  # arrives through the environment because a quoted heredoc interpolates
  # nothing — which is the point: the script below is data, not code this shell
  # should expand.
  mkdir -p "$tmp/fallback/wt/scripts"
  printf 'version: 1\n' >"$tmp/fallback/wt/repobox.workspace.yml"
  printf '#!/bin/sh\n' >"$tmp/fallback/wt/scripts/modal_neura_start.sh"
  local calls="$tmp/fallback/calls.txt"
  : >"$calls"
  cat >"$tmp/fallback/recorder" <<'RECORDER'
#!/bin/sh
# A binary predating both `--environment` on `stack url` (#255) and REPOBOX_ENV:
# without the flag it resolves from the git branch, and a detached HEAD leaves
# it looking for `detached-<sha>`.
printf '%s|REPOBOX_ENV=%s\n' "$*" "${REPOBOX_ENV:-unset}" >>"$GOLDEN_DOGFOOD_SELFTEST_CALLS"
case "$1 $2" in
  "stack --help") printf 'stack\n'; exit 0 ;;
  "stack prune") printf 'HOSTED MODAL:\n'; exit 0 ;;
esac
case "$2" in
  status)
    # Pretty-printed on purpose: the one-shot shape, through the slurping parser.
    printf '{\n  "schema_version": 1,\n  "data": {\n    "bindings": [ { "kind": "code", "health_state": "healthy" } ],\n    "liveness": { "state": "running" },\n    "runtime": { "sandbox_id": "sb-selftest", "gateway_url": "https://example.invalid", "readiness": "ready" }\n  }\n}\n'
    exit 0 ;;
  url)
    case "$*" in
      *--environment*)
        printf '{"schema_version":1,"error":{"kind":"usage","code":"cli_usage_error","message":"error: unexpected argument --environment found"}}\n' >&2
        exit 2 ;;
      *)
        printf '{"schema_version":1,"error":{"code":"stack_not_running","message":"no hosted record under workspaces/w-1/detached-97bad7560aa6-9f2c/hosted/modal"}}\n' >&2
        exit 3 ;;
    esac ;;
  logs) printf '{"event":"hosted_log_eof","data":{"reason":"interrupted","stream_errors":0}}\n'; exit 0 ;;
  exec)
    case "$*" in
      # The capability probe.
      *"/bin/sh -c"*) exit 0 ;;
      # The authed lane, answering the way a sandbox whose sign-in failed does.
      *)
        printf '{"event":"hosted_exec_output","data":{"line":"AUTHED login=400 login_port=3517 signin_header=sent signed_in_jar=none data=200 source=pepper"}}\n'
        printf '{"event":"hosted_exec_output","data":{"line":"AUTHED_BODY Bad Request: dev login is a GET"}}\n'
        printf '{"event":"result","data":{"exit_code":0}}\n'
        exit 0 ;;
    esac ;;
  *) exit 0 ;;
esac
RECORDER
  chmod 700 "$tmp/fallback/recorder"
  GOLDEN_DOGFOOD_SELFTEST_CALLS="$calls" "$0" --phase 2 --auth-mode off \
    --env-prefix gd-selftest --results-dir "$tmp/fallback/results" \
    --binary "$tmp/fallback/recorder" "$tmp/fallback/wt" \
    >"$tmp/fallback/out.txt" 2>&1 || true
  if grep -q 'stack url .*--environment gd-selftest-primary|REPOBOX_ENV=unset' "$calls" &&
     grep -q 'stack url [^|]*|REPOBOX_ENV=gd-selftest-primary' "$calls"; then
    selftest_ok "the pre-#255 fallback retries with REPOBOX_ENV naming the environment, which the flagged call does not need"
  else
    printf 'SELFTEST detail: stack url calls were:\n'; grep 'stack url' "$calls" | sed 's/^/  /'
    selftest_fail "the pre-#255 stack url fallback did not carry REPOBOX_ENV to its child"
  fi
  if grep -v 'stack url' "$calls" | grep -q 'REPOBOX_ENV=gd-selftest-primary'; then
    printf 'SELFTEST detail: other calls carrying it:\n'
    grep -v 'stack url' "$calls" | grep 'REPOBOX_ENV=gd-selftest-primary' | sed 's/^/  /'
    selftest_fail "REPOBOX_ENV leaked beyond the fallback child"
  else
    selftest_ok "REPOBOX_ENV is set for that one child only, not for every command of the run"
  fi
  if grep -q 'NAME=url_gateway VERDICT=SKIPPED EVIDENCE=this binary predates both' "$tmp/fallback/out.txt"; then
    selftest_ok "a binary predating REPOBOX_ENV too is reported SKIPPED, naming why, rather than FAILED"
  else
    printf 'SELFTEST detail:\n'; grep 'url_gateway' "$tmp/fallback/out.txt" | sed 's/^/  /'
    selftest_fail "a binary that cannot be asked about the environment was not reported as SKIPPED"
  fi

  # The same run with the sandbox authed lane on, against a recorder whose
  # sign-in fails: this is the whole failure-capture path — the sandbox emits
  # the markers, the gate extracts them from the exec capture, and the verdict
  # carries the body. Driving the parser alone would miss a caller that stopped
  # asking for the body at all.
  GOLDEN_DOGFOOD_SELFTEST_CALLS="$calls" "$0" --phase 2 --auth-mode sandbox \
    --env-prefix gd-selftest --results-dir "$tmp/fallback/authed" \
    --binary "$tmp/fallback/recorder" "$tmp/fallback/wt" \
    >"$tmp/fallback/authed.txt" 2>&1 || true
  if grep -q 'NAME=authed_session_cookie VERDICT=FAIL EVIDENCE=.*login_port=3517.*body: Bad Request: dev login is a GET' \
    "$tmp/fallback/authed.txt"; then
    selftest_ok "a failed in-sandbox sign-in carries its port and its response body from the exec capture into the verdict, end to end"
  else
    printf 'SELFTEST detail:\n'; grep 'authed_' "$tmp/fallback/authed.txt" | sed 's/^/  /'
    selftest_fail "the failed sign-in's body did not reach the verdict through the real lane"
  fi

  # --- the sign-in reads a cookie jar, not a substring ---------------------
  #
  # #270: the sandbox lane reported `login=400 signed_in_jar=no` on every run
  # while the read that followed passed. Four things were wrong with the
  # request and one with the assertion — it grepped the whole jar for
  # `wos-session`, which is both the wrong name for the certified posture and a
  # match that a path or a domain could satisfy. A Netscape jar keeps the name
  # in the sixth tab-separated field, so that is the field this reads.
  local jar="$fixtures/jar"
  printf '# Netscape HTTP Cookie File\n' >"$jar"
  printf '127.0.0.1\tFALSE\t/\tFALSE\t0\tneura-sandbox-session\t1\n' >>"$jar"
  printf '# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t0\twos-session\tabc\n' \
    >"$fixtures/jar-wos"
  # The trap: the name present only as a path and as a value, never as a name.
  printf '# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/wos-session\tFALSE\t0\tcsrf\twos-session\n' \
    >"$fixtures/jar-decoy"
  printf '# Netscape HTTP Cookie File\n' >"$fixtures/jar-empty"
  if [ "$(session_cookie_in_jar "$jar")" = neura-sandbox-session ] &&
     [ "$(session_cookie_in_jar "$fixtures/jar-wos")" = wos-session ] &&
     [ -z "$(session_cookie_in_jar "$fixtures/jar-decoy")" ] &&
     [ -z "$(session_cookie_in_jar "$fixtures/jar-empty")" ] &&
     [ -z "$(session_cookie_in_jar "$fixtures/does-not-exist")" ]; then
    selftest_ok "the session cookie is read out of the jar's name field, so a path or a value carrying the name is not a sign-in"
  else
    selftest_fail "the cookie jar check does not read the name field: a decoy path or value passes for a session"
  fi

  # --- and the in-sandbox request is the certified one ---------------------
  local sandbox_script
  sandbox_script=$(sandbox_authed_script)
  if printf '%s' "$sandbox_script" | sh -n 2>/dev/null; then
    selftest_ok "the in-sandbox sign-in script parses as POSIX sh, which is what stack exec will run it with"
  else
    selftest_fail "the in-sandbox sign-in script is not valid POSIX sh"
  fi
  local shape_ok=1 missing="" fragment
  # The jar fragment names the sandbox script's own variable, which this shell
  # must not expand — it is text being searched for, not a path being read.
  # shellcheck disable=SC2016
  for fragment in '?persona=default&to=/tickets' ' -L ' '-c "$d/jar" -b "$d/jar"' 'AUTHED_BODY'; do
    case "$sandbox_script" in
      *"$fragment"*) ;;
      *) shape_ok=0; missing="${missing:+$missing, }$fragment" ;;
    esac
  done
  if [ "$shape_ok" -eq 1 ]; then
    selftest_ok "the in-sandbox sign-in mirrors the certified caller: GET with persona and to, following the redirect, jar read and written, body kept on failure"
  else
    selftest_fail "the in-sandbox sign-in no longer matches the certified caller; missing: $missing"
  fi
  case "$sandbox_script" in
    *"-X POST"*)
      selftest_fail "the in-sandbox sign-in still sends the POST the route does not answer" ;;
    *)
      selftest_ok "the in-sandbox sign-in sends no POST, because the route answers a GET" ;;
  esac

  # --- the dev-login secret rides in a config file, never anywhere else -----
  #
  # The certified posture exports DEV_LOGIN_LOOPBACK=false, so the secret is the
  # only thing that clears the route — but a credential has exactly one safe
  # path out of this gate. Not argv, which is world-readable in /proc; not the
  # query string, which is a shape the leak scanner hunts; not any evidence
  # line. These assert the shape, and the block below asserts the behaviour.
  # The patterns name the sandbox script's own variables; this shell must not
  # expand them, because they are text being searched for.
  # shellcheck disable=SC2016
  case "$sandbox_script" in
    *'--config "$d/curlrc"'*) selftest_ok "the sign-in reads its header from a curl config file" ;;
    *) selftest_fail "the sign-in does not take its dev-login header from a config file" ;;
  esac
  case "$sandbox_script" in
    *"-H "*x-dev-login-secret*|*"--header "*x-dev-login-secret*)
      selftest_fail "the dev-login secret is passed on argv, which is world-readable in /proc" ;;
    *) selftest_ok "the dev-login secret never appears as a curl argument" ;;
  esac
  case "$sandbox_script" in
    *"secret="*"$AUTH_LOGIN_PATH"*|*"$AUTH_LOGIN_QUERY"*"secret="*|*"?secret="*|*"&secret="*)
      selftest_fail "the sign-in uses the ?secret= query form, which the leak scanner hunts for good reason" ;;
    *) selftest_ok "the sign-in never puts the secret in the query string, though the route would accept it there" ;;
  esac

  # Behaviour: run the block with a canary, and prove the canary reaches the
  # 0600 config file and nothing else.
  local secret_block canary='EXAMPLE-not-a-real-dev-login-secret'
  secret_block=$(printf '%s' "$sandbox_script" |
    sed -n '/^# --- secret header ---$/,/^# --- end secret header ---$/p')
  if [ -z "$secret_block" ]; then
    selftest_fail "the sandbox script carries no secret-header block to exercise"
  else
    local sdir sent_h absent_h
    sdir=$(mktemp -d)
    sent_h=$(cd "$sdir" && DEV_LOGIN_SECRET="$canary" d=. sh -c "$secret_block"'
printf %s "$h"')
    if [ "$sent_h" = sent ] && grep -q "x-dev-login-secret: $canary" "$sdir/curlrc"; then
      selftest_ok "the secret reaches the curl config file, which is where curl reads it from"
    else
      selftest_fail "the secret did not reach the config file the sign-in reads"
    fi
    if [ "$(stat -c '%a' "$sdir/curlrc" 2>/dev/null || printf '?')" = 600 ]; then
      selftest_ok "that config file is mode 600, so nothing else on the box can read the secret out of it"
    else
      selftest_fail "the curl config carrying the secret is not mode 600"
    fi
    # shellcheck disable=SC2016 # $h is read by the inner sh, not by this one
    absent_h=$(cd "$sdir" && env -u DEV_LOGIN_SECRET d=. sh -c "$secret_block"'
printf %s "$h"')
    if [ "$absent_h" = absent ] && [ ! -s "$sdir/curlrc" ]; then
      selftest_ok "with no DEV_LOGIN_SECRET the header is reported absent and no config is written, rather than an empty header sent"
    else
      selftest_fail "a missing DEV_LOGIN_SECRET did not report itself as absent"
    fi
    rm -rf "$sdir"
  fi
  case "$sandbox_script" in
    *"$canary"*) selftest_fail "the gate interpolated a secret into the script text it sends" ;;
    *) selftest_ok "the script carries the variable name, never a value: the expansion happens inside the sandbox" ;;
  esac

  # --- and it signs in on the frontend's port, not through nginx -----------
  #
  # #277: the same request is a 403 through nginx on 8080 and a sign-in against
  # the frontend. The proxy sets `X-Forwarded-Proto https` unconditionally and
  # the route's loopback bypass refuses on that header alone, before it looks at
  # the host — so the E2E branch, which sits after that check, never runs. The
  # data round trip stays on 8080 deliberately: that is the surface the gateway
  # serves, and a cookie is scoped to a host, not a port.
  local login_line data_line
  login_line=$(printf '%s' "$sandbox_script" | grep -n "$AUTH_LOGIN_PATH" | head -1)
  data_line=$(printf '%s' "$sandbox_script" | grep -n "$AUTH_DATA_PATH" | head -1)
  # The pattern names the sandbox script's own variable; this shell must not
  # expand it, because it is text being searched for.
  # shellcheck disable=SC2016
  case "$login_line" in
    *':$p'*) selftest_ok "the sign-in goes to the frontend port the script resolved, not to a literal" ;;
    *) printf 'SELFTEST detail: %s\n' "$login_line"
       selftest_fail "the sign-in does not use the resolved frontend port" ;;
  esac
  case "$login_line" in
    *:8080*) selftest_fail "the sign-in still goes through nginx on 8080, which answers it 403" ;;
    *) selftest_ok "the sign-in does not go through nginx, whose X-Forwarded-Proto the loopback bypass refuses" ;;
  esac
  case "$data_line" in
    *:8080*) selftest_ok "the data round trip still goes through the gateway on 8080, which is the surface it proves" ;;
    *) printf 'SELFTEST detail: %s\n' "$data_line"
       selftest_fail "the data round trip moved off the gateway" ;;
  esac
  # The resolution block is executed rather than read: it is the one piece of
  # the sandbox script whose behaviour, not just its text, decides which port
  # the sign-in reaches, and precedence bugs do not show up in a substring.
  local resolve
  resolve=$(printf '%s' "$sandbox_script" |
    sed -n '/^# --- port resolution ---$/,/^# --- end port resolution ---$/p')
  if [ -z "$resolve" ]; then
    selftest_fail "the sandbox script carries no port resolution block to exercise"
  else
    local got_default got_env got_bad
    got_default=$(FE_PORT='' sh -c "$resolve"'
printf %s "$p"')
    got_env=$(FE_PORT=4001 sh -c "$resolve"'
printf %s "$p"')
    got_bad=$(FE_PORT=not-a-port sh -c "$resolve"'
printf %s "$p"')
    if [ "$got_default" = "$AUTH_FRONTEND_PORT" ] && [ "$got_env" = 4001 ] &&
       [ "$got_bad" = "$AUTH_FRONTEND_PORT" ]; then
      selftest_ok "the port is FE_PORT when the sandbox exports a usable one, $AUTH_FRONTEND_PORT otherwise, and a malformed FE_PORT is ignored rather than sent"
    else
      printf 'SELFTEST detail: default=%s env=%s malformed=%s\n' "$got_default" "$got_env" "$got_bad"
      selftest_fail "the frontend port is not resolved the way the certified callers derive theirs"
    fi
    # And an explicit --auth-frontend-port beats whatever the sandbox says.
    local explicit_script explicit_resolve got_explicit
    explicit_script=$(AUTH_FRONTEND_PORT=4999 AUTH_FRONTEND_PORT_EXPLICIT=1 sandbox_authed_script)
    explicit_resolve=$(printf '%s' "$explicit_script" |
      sed -n '/^# --- port resolution ---$/,/^# --- end port resolution ---$/p')
    got_explicit=$(FE_PORT=4001 sh -c "$explicit_resolve"'
printf %s "$p"')
    if [ "$got_explicit" = 4999 ]; then
      selftest_ok "an explicit --auth-frontend-port beats a FE_PORT the sandbox exports, because an operator reaching for the flag is correcting something"
    else
      printf 'SELFTEST detail: explicit gave %s\n' "$got_explicit"
      selftest_fail "the sandbox's FE_PORT overrode the operator's --auth-frontend-port"
    fi
  fi
  case "$sandbox_script" in
    *"login_port=\$p"*) selftest_ok "the assertion line carries the port it signed in on, so the evidence can name it" ;;
    *) selftest_fail "the assertion line does not report which port answered" ;;
  esac

  # --- and a failed sign-in keeps the body that says why -------------------
  #
  # The 400 in runs B and C went to /dev/null, so the one response that could
  # have explained it was discarded. These drive the verdict from recorded
  # assertion lines, which is the only way to reach the failure branch without
  # a sandbox that fails.
  # Driven through the same parser production uses, from a capture shaped like
  # the JSONL `stack exec` streams: the markers travel inside JSON strings, and
  # a regression in *extracting* them would drop the body just as surely as one
  # in emitting it.
  {
    printf '{"event":"hosted_exec_output","data":{"line":"AUTHED login=400 login_port=3517 signin_header=sent signed_in_jar=none data=200 source=pepper"}}\n'
    printf '{"event":"hosted_exec_output","data":{"line":"AUTHED_BODY Bad Request: dev login is a GET"}}\n'
    printf '{"event":"result","data":{"exit_code":0}}\n'
  } >"$fixtures/authed-exec.jsonl"
  printf '{"event":"hosted_exec_output","data":{"line":"AUTHED login=200 signed_in_jar=neura-sandbox-session data=200 source=pepper"}}\n' \
    >"$fixtures/authed-exec-ok.jsonl"
  local parsed_line parsed_body
  parsed_line=$(authed_marker_line "$fixtures/authed-exec.jsonl" AUTHED)
  parsed_body=$(authed_marker_line "$fixtures/authed-exec.jsonl" AUTHED_BODY)
  parsed_body=${parsed_body#AUTHED_BODY }
  if [ "$parsed_line" = "AUTHED login=400 login_port=3517 signin_header=sent signed_in_jar=none data=200 source=pepper" ] &&
     [ "$parsed_body" = "Bad Request: dev login is a GET" ]; then
    selftest_ok "both markers are extracted whole from a stack exec capture, and the body keeps its own text"
  else
    printf 'SELFTEST detail: line=[%s] body=[%s]\n' "$parsed_line" "$parsed_body"
    selftest_fail "the AUTHED markers are not extracted from the capture the exec streams"
  fi
  if [ -z "$(authed_marker_line "$fixtures/authed-exec-ok.jsonl" AUTHED_BODY)" ] &&
     [ -z "$(authed_marker_line "$fixtures/does-not-exist" AUTHED)" ]; then
    selftest_ok "a sign-in that answered 2xx carries no body marker, and a missing capture yields nothing rather than erroring"
  else
    selftest_fail "a capture with no body marker, or no capture at all, did not yield an empty body"
  fi

  : >"$VERDICT_FILE"
  # The complete failure path: capture in, verdict out.
  check_authed_session_cookie "$parsed_line" "$parsed_body"
  if grep -q 'VERDICT=FAIL EVIDENCE=.*signed_in_jar=none.*; body: Bad Request: dev login is a GET' "$VERDICT_FILE"; then
    selftest_ok "a failed sign-in carries its body from the exec capture all the way into the verdict line"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "the login body did not survive the trip from capture to verdict"
  fi

  : >"$VERDICT_FILE"
  check_authed_session_cookie \
    "AUTHED login=200 login_port=3517 signin_header=sent signed_in_jar=neura-sandbox-session data=200 source=pepper" ""
  check_authed_session_cookie \
    "AUTHED login=400 signed_in_jar=none data=200 source=pepper" \
    "Bad Request: dev login is a GET"
  check_authed_session_cookie \
    "AUTHED login=000 login_port=3517 signin_header=sent signed_in_jar=none data=000 source=none" ""
  # A missing credential is its own failure, named by variable, not "no cookie".
  check_authed_session_cookie \
    "AUTHED login=403 login_port=3517 signin_header=absent signed_in_jar=none data=200 source=pepper" \
    "Forbidden"
  if [ "$(grep -c 'NAME=authed_session_cookie VERDICT=PASS' "$VERDICT_FILE")" -eq 1 ] &&
     [ "$(grep -c 'NAME=authed_session_cookie VERDICT=FAIL' "$VERDICT_FILE")" -eq 3 ]; then
    selftest_ok "a jar carrying the certified cookie passes, and one carrying none fails"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "the in-sandbox cookie verdict does not follow the assertion line"
  fi
  if grep -q 'body: Bad Request: dev login is a GET' "$VERDICT_FILE"; then
    selftest_ok "a failed sign-in carries the response body into its evidence, which is what -o /dev/null was throwing away"
  else
    printf 'SELFTEST detail:\n'; grep 'authed_session_cookie' "$VERDICT_FILE" | sed 's/^/  /'
    selftest_fail "a failed sign-in dropped the body that says why"
  fi
  if [ "$(grep -c 'signed_in_jar=none.*; body:' "$VERDICT_FILE")" -eq 2 ]; then
    selftest_ok "and a failure with no body says so plainly rather than trailing an empty one"
  else
    selftest_fail "the evidence carries an empty body clause when there is no body"
  fi
  if grep -q 'DEV_LOGIN_SECRET is not in the sandbox environment' "$VERDICT_FILE" &&
     grep -q 'DEV_LOGIN_LOOPBACK=false' "$VERDICT_FILE"; then
    selftest_ok "a sign-in with no secret to send is failed by naming DEV_LOGIN_SECRET and the posture that makes it necessary, not as a missing cookie"
  else
    printf 'SELFTEST detail:\n'; grep 'authed_session_cookie' "$VERDICT_FILE" | sed 's/^/  /'
    selftest_fail "a missing DEV_LOGIN_SECRET is reported as though the route refused a well-formed sign-in"
  fi
  if grep -q 'VERDICT=PASS EVIDENCE=.*dev-login secret header sent' "$VERDICT_FILE"; then
    selftest_ok "a passing sign-in records that the header was sent, without recording what it was"
  else
    selftest_fail "the passing evidence does not say whether the secret header was sent"
  fi
  if grep -q 'NAME=authed_session_cookie VERDICT=PASS EVIDENCE=.*on port 3517.*neura-sandbox-session' "$VERDICT_FILE"; then
    selftest_ok "the passing evidence names the port it signed in on and which cookie it found, because both decide what the run proved"
  else
    selftest_fail "the passing evidence does not name the cookie it found"
  fi
  VERDICT_FILE="$tmp/verdicts.txt"

  # --- the host lane sends that same request ------------------------------
  #
  # The host lane needs a live stack and a DEV_LOGIN_SECRET to run at all, so
  # nothing else here or in CI ever sends its request. Reading the argv is the
  # only offline guard against it drifting back to the POST that runs B and C
  # reported as `login=400`.
  local -a host_args=()
  mapfile -t host_args < <(host_login_curl_args "$fixtures/curlrc" "$jar" "$fixtures/login.body" https://example.invalid/)
  local host_argv=" ${host_args[*]} "
  local host_ok=1 host_missing=""
  for fragment in "--location" "--cookie-jar $jar" "--cookie $jar" \
    "--output $fixtures/login.body" "https://example.invalid$AUTH_LOGIN_PATH?$AUTH_LOGIN_QUERY"; do
    case "$host_argv" in
      *"$fragment"*) ;;
      *) host_ok=0; host_missing="${host_missing:+$host_missing, }$fragment" ;;
    esac
  done
  if [ "$host_ok" -eq 1 ]; then
    selftest_ok "the host lane sends the certified request too: GET with persona and to, following the redirect, jar read and written, body kept"
  else
    printf 'SELFTEST detail: argv was: %s\n' "$host_argv"
    selftest_fail "the host lane's sign-in no longer matches the certified caller; missing: $host_missing"
  fi
  case "$host_argv" in
    *" --request "*|*" -X "*)
      selftest_fail "the host lane's sign-in names a method again; the route answers a GET" ;;
    *)
      selftest_ok "the host lane names no method, so it sends the GET the route answers" ;;
  esac

  # --- stack url and stack status have to name the same gateway ------------
  #
  # #255 contracts them to be the same value for a hosted environment, so a
  # status envelope that omits `runtime.gateway_url` while `stack url` names one
  # is that disagreement at its starkest — a FAIL, not something to skip past.
  # The one unanswerable case is `stack url` naming nothing, and `url_gateway`
  # has already failed for that.
  : >"$VERDICT_FILE"
  local saved_primary_env=$PRIMARY_ENV
  PRIMARY_ENV=gd-selftest-primary
  check_url_matches_status https://example.invalid https://example.invalid "asked for gd-selftest-primary"
  check_url_matches_status https://example.invalid https://other.invalid "asked for gd-selftest-primary"
  check_url_matches_status https://example.invalid "" "asked for gd-selftest-primary"
  check_url_matches_status "" https://example.invalid "asked for gd-selftest-primary"
  PRIMARY_ENV=$saved_primary_env
  if [ "$(grep -c 'NAME=url_matches_status VERDICT=PASS' "$VERDICT_FILE")" -eq 1 ] &&
     [ "$(grep -c 'NAME=url_matches_status VERDICT=FAIL' "$VERDICT_FILE")" -eq 2 ] &&
     [ "$(grep -c 'NAME=url_matches_status VERDICT=SKIPPED' "$VERDICT_FILE")" -eq 1 ]; then
    selftest_ok "two gateways that disagree, and a status envelope missing the gateway the contract names, both fail; only stack url naming nothing is skipped"
  else
    printf 'SELFTEST detail:\n'; sed 's/^/  /' "$VERDICT_FILE"
    selftest_fail "the stack url / stack status agreement check does not fail a broken contract"
  fi
  if grep -q 'stack status carried no runtime.gateway_url' "$VERDICT_FILE"; then
    selftest_ok "a status envelope with no gateway is named as that, not as a mismatch"
  else
    selftest_fail "a missing status gateway is not distinguishable from a mismatch"
  fi
  VERDICT_FILE="$tmp/verdicts.txt"

  PASSED_ITEMS=0; SKIPPED_ITEMS=0; FAILED_ITEMS=0

  # --- leak scanner: shapes it must catch --------------------------------
  #
  # Every credential-shaped value here is ASSEMBLED at run time from a provider
  # prefix and a body that says out loud it is not a key, and the two halves
  # never sit adjacent in the source. Nothing in this repository's tree — or in
  # its history — may carry a literal in the shape of a live credential.
  #
  # This is not fastidiousness. This repository's own CI runs
  # `gitleaks git --redact` over the commit graph (.github/workflows/ci.yml),
  # so one key-shaped literal fails the gate on every commit from then on,
  # forever, and the honest fix is expensive: a history rewrite. Allowlisting
  # the file is the wrong answer — an allowlisted path is where a real leak
  # hides later. So the shape is built, never written. The scanner under test
  # sees the identical bytes either way, which is the whole point: it is the
  # assembled string that is fed to `leak_scan`, so nothing about the rules
  # being tested is weakened. This is the same playbook PR #242 used for the
  # redactor's own provider-token fixtures.
  local example_pw='EXAMPLE-not-a-real-password' reference
  local example_body='EXAMPLEnotarealcredential0123'
  # shellcheck disable=SC2016 # fixture text, not expansions this shell performs
  {
    printf 'DATABASE_URL=%s://user:%s@db.example:5432/app\n' postgres "$example_pw"
    printf 'connecting to %s://svc:%s@api.example/v1\n' https "$example_pw"
    printf 'encoded %s%s%s%s%s\n' 'postgres' '%3A%2F%2Fuser%3A' 'EXAMPLEnotarealpw' '%40db.example' '%2Fapp'
    printf 'token %s%s\n' 'ghp_' "$example_body"
    printf 'token %s%s\n' 'ghp' '-EXAMPLEgithubtokennotreal'
    printf 'short prefix %s%s\n' 'ak' '-EXAMPLEnotarealkey'
    printf 'slack %s%s\n' 'xoxb' '-111111111111-abcdefghijkl'
    printf 'aws %s%s\n' 'AKIA' 'EXAMPLE7NOTAREALKEYI'
    printf 'bearer %s.%s.%s\n' 'eyJhbGciOiJIUzI1NiJ9' 'eyJzdWIiOiIxMjM0NTY3ODkwIn0' 'c2lnbmF0dXJl'
    printf 'GET /login?%s=%s HTTP/1.1\n' 'secret' 'EXAMPLEnotarealvalue'
    printf 'Authorization: Bearer %s\n' "$example_body"
    printf '{"db": {"%s": "%s"}}\n' 'password' "$example_pw"
    printf 'MinIO %s: %s\n' 'SecretKey' "$example_body"
    printf 'proxy-authorization: Basic %s\n' "$example_body"
    printf '%s=%s\n' 'cookie' "$example_body"
    # The same header the sign-in writes, but expanded: a value on that line is
    # still a finding, which is the half of #281 that must not get lost.
    printf 'header = "x-dev-login-secret: %s"\n' "$example_body"
    printf '%s=%s\n' 'DEV_LOGIN_SECRET' "$example_body"
    printf 'MINIO_ROOT_PASSWORD=%s\n' "$(printf 'b%.0s' $(seq 1 48))"
    printf 'INFISICAL_TOKEN=%s\n' 'st.abcdefghij.klmnopqrst'
    printf '{"env": {"%s": "%s"}}\n' 'MODAL_TOKEN_SECRET' "$example_body"
    printf 'mc alias set local http://127.0.0.1:9000 rbx%s %s\n' 'abc123def456' "$(printf 'c%.0s' $(seq 1 40))1"
    printf 'dev_login_url: %s%s\n' 'https://example/api/dev/login?secret=' 'EXAMPLEnotarealvalue'
  } >"$fixtures/leaky.log"

  # --- leak scanner: a marker on the line must not hide the rest of it ----
  # The redactor firing on one substring says nothing about the next one. This
  # line carries a masked bearer token AND an unmasked DSN password; whole-line
  # exclusion reported it clean.
  printf 'nginx: Authorization: Bearer %s upstream=%s://u:%s@db.example/app\n' \
    '[redacted: credential]' 'postgres' "$example_pw" >"$fixtures/marker-mixed.log"

  # --- leak scanner: shapes it must NOT flag ------------------------------
  #
  # Every `$` below is fixture text being written to a file, never something
  # this shell should expand — that is the whole point of the shapes.
  # shellcheck disable=SC2016
  {
    printf 'pinned repobox ref d5cad805b8e5e57f742d300f6177e34540e105ca\n'
    printf 'image digest sha256:%s\n' "$(printf 'a1%.0s' $(seq 1 32))"
    printf 'md5 %s\n' "$(printf '0f%.0s' $(seq 1 16))"
    printf 'MODAL_TOKEN_ID is present in the environment\n'
    printf 'XATA_ORG_API_KEY is never injected into the sandbox\n'
    printf 'NAME=[redacted] and [redacted: credential] and [redacted: high-entropy value]\n'
    printf 'gateway https://[masked-host]/api-health answered 200\n'
    printf 'DEV_LOGIN_SECRET is derived per launch and never emitted\n'
    # #281: the authed lane's own presence guard, verbatim. A parameter
    # expansion's default operator is not an assignment separator, and this
    # line carries no value — run F failed its own leak scan on it. The other
    # four expansion forms are here because they are the same shape.
    printf 'if [ -n "${%s:-}" ]; then\n' 'DEV_LOGIN_SECRET'
    printf 'p=${%s}\n' 'MODAL_TOKEN_SECRET'
    printf ': ${%s:?must be set}\n' 'INFISICAL_TOKEN'
    printf 'q=${%s:+yes}\n' 'DATABASE_URL'
    printf 'v=${%s:-""}\n' 'DEV_LOGIN_SECRET'
    # A default that is another *reference* exposes no literal, quoted or not.
    printf 'w=${%s:-"$DEFAULT_SECRET"}\n' 'DEV_LOGIN_SECRET'
    printf 'x=${%s="$TOKEN_FILE"}\n' 'XATA_API_TOKEN'
    # Every shell reference form, not just a named one: positional and special
    # parameters expose no literal either, and a rule that fired on `$1` or
    # `$?` would fail a run for ordinary shell.
    printf 'y=%s=$OTHER\n' 'DEV_LOGIN_SECRET'
    printf 'y2=%s="$OTHER"\n' 'DEV_LOGIN_SECRET'
    for reference in '$1' '$12' '$?' '$$' '$@' '$*' '$#' '$!' '$-' '$0' '${OTHER}'; do
      printf 'z=%s=%s\n' 'DEV_LOGIN_SECRET' "$reference"
    done
    printf 'z=${%s:-$1}\n' 'DEV_LOGIN_SECRET'
    # A substring, a trim and a replacement: operators over the value, never a
    # value of their own. The assigning forms are NOT here — they carry a
    # literal, and they belong in the fixture that must fire.
    printf 's=${%s:0:4}\n' 'DEV_LOGIN_SECRET'
    printf 't=${%s#prefix}\n' 'RAILWAY_TOKEN'
    printf 'u=${%s/a/b}\n' 'XATA_API_KEY'
    # And the line that writes the header: a variable *reference*, never a
    # value, which is how the sign-in gets the secret into curl's config.
    printf 'printf %s %s >"$d/curlrc"\n' \
      "'header = \"x-dev-login-secret: %s\"'" '"$DEV_LOGIN_SECRET"'
    # The sandbox runs Next.js behind nginx and item 2 captures its logs, so
    # these four shapes arrive by the hundred on an ordinary healthy run.
    printf 'Authorization: Bearer %s\n' '[redacted: credential]'
    printf 'set-cookie: header name is WORKOS_COOKIE_NAME\n'
    # The in-sandbox authed lane's own result marker. `cookie=yes` was masked
    # to `cookie=[redacted]` by repobox's redactor, so the check could never
    # observe its own success — and so was `session_cookie_present=yes`, because
    # `name_is_secret_ish` drops any name *containing* COOKIE or SESSION. This
    # name carries neither. The binding proof is a unit test beside that rule
    # (`the_golden_dogfood_authed_marker_survives_redaction`), because these
    # fixtures only exercise the gate's mirror of the rules; this line keeps the
    # gate's own scanner honest about it too.
    printf 'AUTHED login=200 %s=yes data=200 source=pepper\n' 'signed_in_jar'
    printf 'the Cookie: header is masked by the redactor\n'
    printf 'integrity sha512-%s\n' 'Kk8vLKlPuBHDMTIni6MRr4wGuMk2mFaBGMLnotarealintegrityvalue0123456789'
    printf 'webpack asset main.%s.js\n' '9c2e4f8a1b7d60359c2e4f8a1b7d6035ab'
  } >"$fixtures/benign.log"

  report="$tmp/leak-report.txt"
  leak_scan "$fixtures" "$report"
  for rule in dsn_password encoded_dsn_password url_userinfo provider_token slack_token \
    aws_access_key jwt query_credential credential_header secret_assignment \
    denied_name_assignment dev_login_url minted_object_store_key high_entropy; do
    # The rule name goes LAST on the line. `dev_login_url` followed by a space
    # and a letter is itself a match for the `dev_login_url` rule, so a
    # transcript that named the rule mid-sentence failed the run's own leak
    # scan — item 8 writes this transcript into the results directory, and item
    # 8 is in the default `all` selector, so no default run could ever be green.
    if grep -q "RULE=$rule " "$report"; then
      selftest_ok "leak rule fired on its fixture: $rule"
    else
      selftest_fail "leak rule did not fire on its fixture: $rule"
    fi
  done
  if grep -q 'RULE=dsn_password .*marker-mixed.log' "$report"; then
    selftest_ok "a redaction marker suppresses only what it replaced, not the rest of the line"
  else
    selftest_fail "a redaction marker on the line hid an unmasked DSN password from the scanner"
  fi
  # #281 by name: the exact line run F failed on, asserted against the two rules
  # that read a parameter expansion's default operator as an assignment. The
  # benign fixture covers it too, but a named check says which defect regressed
  # rather than "something in the benign file fired".
  local guard_line expansion_rules=0 rule_re
  guard_line="$fixtures/expansion-guard.log"
  # shellcheck disable=SC2016 # fixture text: a presence guard, not an expansion
  printf 'if [ -n "${%s:-}" ]; then\n' 'DEV_LOGIN_SECRET' >"$guard_line"
  for rule in secret_assignment denied_name_assignment; do
    rule_re=$(leak_rule_regexes | grep "^$rule|" | cut -d'|' -f2-)
    if grep -Eq "$rule_re" "$guard_line"; then
      expansion_rules=$((expansion_rules + 1))
    fi
  done
  if [ "$expansion_rules" -eq 0 ]; then
    selftest_ok "a presence guard on a denied name is not a finding: a parameter expansion's default operator is not an assignment separator"
  else
    selftest_fail "$expansion_rules rule(s) still read \${NAME:-} as an assignment, which is the false leak run F failed on"
  fi
  # And nothing about a real value is excluded — including the shapes an
  # exclusion built on value characters rather than context would have missed.
  rule_re=$(leak_rule_regexes | grep '^secret_assignment|' | cut -d'|' -f2-)
  local real_assignments=0 real_line
  # shellcheck disable=SC2016 # fixture text: expansions written, never expanded
  # An expansion that *assigns* or *defaults* carries a literal, and a literal
  # beside a denied name is the thing this rule is for. Only the value-free
  # operators are excluded — which is why these four are here and not in the
  # benign fixture.
  {
    printf 'DEV_LOGIN_SECRET=%s\n' "$example_body"
    printf 'DEV_LOGIN_SECRET=:short\n'
    printf 'DEV_LOGIN_SECRET=-dash\n'
    printf 'export MODAL_TOKEN_SECRET=%s\n' "$example_body"
    printf 'd=${DEV_LOGIN_SECRET=%s}\n' "$example_body"
    printf 'e=${XATA_API_TOKEN:=%s}\n' "$example_body"
    printf 'f=${DEV_LOGIN_SECRET:-%s}\n' "$example_body"
    # Quoted, which is how anyone would actually write a literal there.
    printf 'g=${DEV_LOGIN_SECRET="%s"}\n' "$example_body"
    printf "h=\${XATA_API_TOKEN:='%s'}\n" "$example_body"
    # A `$` that is not a reference is a value: this is the shape of a bcrypt
    # hash, and excluding `$` outright would have stopped catching it.
    printf 'i=PASSWORD=$2y$10$%s\n' "$example_body"
    # Single quotes make a `$` literal — that is shell, not an edge case — so
    # these expose a value even though a double-quoted `$OTHER` does not.
    printf "j=DEV_LOGIN_SECRET='\$%s'\n" "$example_body"
    printf "k=XATA_API_TOKEN='\$%s'\n" "$example_body"
    printf "l=\${DEV_LOGIN_SECRET='\$%s'}\n" "$example_body"
  } >"$fixtures/real-assignment.log"
  while IFS= read -r real_line; do
    printf '%s\n' "$real_line" | grep -Eq "$rule_re" && real_assignments=$((real_assignments + 1))
  done <"$fixtures/real-assignment.log"
  if [ "$real_assignments" -eq 13 ]; then
    selftest_ok "every value-bearing form fires: a plain assignment, values starting with : or -, and the expansions that assign or default a literal"
  else
    printf 'SELFTEST detail: %s of 13 value-bearing lines matched\n' "$real_assignments"
    selftest_fail "a value-bearing form slipped past secret_assignment"
  fi

  if grep -q 'benign.log' "$report"; then
    printf 'SELFTEST detail: unexpected findings in the benign fixture:\n'
    grep 'benign.log' "$report" | sed 's/^/  /'
    selftest_fail "the benign fixture produced findings; the scanner cries wolf"
  else
    selftest_ok "no finding in the benign fixture: git sha, digests, redaction markers, bare env names, header prose, an integrity hash and a content-hashed asset are all clean"
  fi
  if [ "$ENTROPY_COLLATERAL" -ge 3 ]; then
    selftest_ok "entropy collateral counted separately ($ENTROPY_COLLATERAL values), consistent with the redactor's documented trade"
  else
    selftest_fail "expected the hex digests to be counted as entropy collateral, saw $ENTROPY_COLLATERAL"
  fi

  # --- --dry-run against a synthetic worktree ----------------------------
  mkdir -p "$tmp/wt/scripts"
  printf 'version: 1\n' >"$tmp/wt/repobox.workspace.yml"
  printf '#!/bin/sh\n' >"$tmp/wt/scripts/modal_neura_start.sh"
  printf 'd5cad805b8e5e57f742d300f6177e34540e105ca\n' >"$tmp/wt/.repobox-pin"
  local candidate=""
  for candidate in "$BINARY" "${CARGO_TARGET_DIR:-$REPOBOX_ROOT/target}/debug/repobox" "$(type -P repobox)"; do
    [ -n "$candidate" ] && [ -x "$candidate" ] &&
      "$candidate" stack --help >/dev/null 2>&1 </dev/null && break
    candidate=""
  done
  if [ -n "$candidate" ]; then
    if "$0" --dry-run --env-prefix gd-selftest --results-dir "$tmp/plan" \
      --binary "$candidate" "$tmp/wt" >"$tmp/plan.txt" 2>&1; then
      selftest_ok "--dry-run validated a synthetic worktree and executed nothing"
    else
      printf 'SELFTEST detail:\n'; sed 's/^/  /' "$tmp/plan.txt"
      selftest_fail "--dry-run against a synthetic worktree failed"
    fi
    if grep -q '^PLAN ITEM=' "$tmp/plan.txt"; then
      selftest_ok "--dry-run emitted per-item PLAN lines"
    else
      selftest_fail "--dry-run emitted no PLAN lines"
    fi
  else
    selftest_skip "no stack-capable repobox binary available, so the --dry-run leg did not run"
  fi

  # --- argument validation ------------------------------------------------
  # These do not need a stack-capable binary: every one of them is rejected
  # before `resolve_binary` runs, which is itself the contract — an argument
  # error must be an argument error, not a report about the binary that would
  # have run. Each must exit 2, the documented usage-error code.
  local argv rc
  while IFS='|' read -r argv rule; do
    [ -n "$argv" ] || continue
    argv=${argv//%WT%/$tmp\/wt}
    argv=${argv//%TMP%/$tmp}
    rc=0
    # shellcheck disable=SC2086 # the argument list is deliberately re-split
    "$0" --dry-run $argv >/dev/null 2>&1 || rc=$?
    if [ "$rc" -eq 2 ]; then
      selftest_ok "rejected with the documented exit 2: $rule"
    elif [ "$rc" -eq 0 ]; then
      selftest_fail "accepted a usage error it documents as exit 2: $rule"
    else
      selftest_fail "rejected with exit $rc, not the documented 2: $rule"
    fi
  done <<'CASES'
--env-prefix NotValid %WT%|an invalid --env-prefix
--env-prefix main %WT%|a reserved base environment name
--env-prefix|a --env-prefix with no value
--env-prefix gd-selftest --phase 99 %WT%|an unknown --phase token
--env-prefix gd-selftest --phase|a --phase with no value
--env-prefix gd-selftest --prune-older-than always %WT%|a --prune-older-than that is not a duration
--env-prefix gd-selftest --auth-frontend-port 0 %WT%|a --auth-frontend-port outside the TCP range
--env-prefix gd-selftest --auth-frontend-port nginx %WT%|a --auth-frontend-port that is not a number
--env-prefix gd-selftest --binary /tmp %WT%|a --binary that is a directory, not a file
--env-prefix gd-selftest %WT% %WT%|the same worktree named twice
--env-prefix gd-selftest %TMP%|a worktree with no repobox.workspace.yml
CASES

  rm -rf "$tmp"
  if [ "$SELFTEST_FAILURES" -ne 0 ]; then
    printf 'SELFTEST: %s check(s) failed, %s skipped\n' "$SELFTEST_FAILURES" "$SELFTEST_SKIPS"
    return 1
  fi
  if [ "$SELFTEST_SKIPS" -ne 0 ]; then
    printf 'SELFTEST: no check failed, but %s did not run — this is not a pass\n' "$SELFTEST_SKIPS"
    return 3
  fi
  printf 'SELFTEST: all checks passed\n'
  return 0
}

# ---------------------------------------------------------------------------
# --dry-run: validate arguments, preflights and per-item preconditions, print
# the plan, execute no phase. The only binary invocations here are
# `--version --json` and `stack prune --help`: read-only, no network, no state,
# and they are what makes the plan's feature detection honest rather than
# hopeful.
# ---------------------------------------------------------------------------

plan() { # plan <item> <would> <reason>
  emit "PLAN ITEM=$1 WOULD=$2 REASON=$(oneline "$3")"
}

dry_run_plan() {
  local reason extras=$((${#WORKTREES[@]} - 1)) concurrent doc

  note "binary $BINARY${BINARY_SHA:+ (git ${BINARY_SHA})}"
  note "primary worktree $PRIMARY_WORKTREE${PIN_SHA:+, pinned to ${PIN_SHA:0:12}}"
  note "extra worktrees: $extras; env prefix: $ENV_PREFIX; results: $RESULTS_DIR"
  note "budgets: ready ${READY_BUDGET_SECONDS}s, exited ${EXITED_BUDGET_SECONDS}s, follow ${FOLLOW_SECONDS}s"
  note "feature hosted reap: $FEATURE_HOSTED_REAP ($FEATURE_HOSTED_REAP_WHY)"
  note "feature hosted exec: $FEATURE_HOSTED_EXEC ($FEATURE_HOSTED_EXEC_WHY)"

  if phase_selected 1; then
    if reason=$(phase_1_preflight); then
      plan 1 RUN "would launch $(env_name primary) from the primary worktree and time it against ${READY_BUDGET_SECONDS}s"
    else
      plan 1 SKIPPED "$reason"
    fi
  fi
  if phase_selected 2; then
    case "$AUTH_MODE" in
      off) plan 2 RUN "status, url and logs only; the authed leg is off by request" ;;
      host) if env_present DEV_LOGIN_SECRET; then
              plan 2 RUN "host-side authed leg, secret read from DEV_LOGIN_SECRET by name"
            else
              plan 2 RUN "status, url and logs would run; the authed leg would be SKIPPED (DEV_LOGIN_SECRET absent)"
            fi ;;
      sandbox) plan 2 RUN "in-sandbox authed leg, gated on ADR 0001 PR7 exec at run time" ;;
      auto) if env_present DEV_LOGIN_SECRET; then
              plan 2 RUN "authed leg would take the host lane (DEV_LOGIN_SECRET present by name)"
            else
              plan 2 RUN "authed leg would take the sandbox lane if exec is present, else SKIPPED"
            fi ;;
    esac
  fi
  if phase_selected 3; then
    plan 3 RUN "exec is probed behaviourally against the live sandbox; a refusal code SKIPs the item"
  fi
  if phase_selected 4; then
    concurrent=$((extras + 1))
    if [ "$concurrent" -ge 3 ]; then
      plan 4 RUN "$concurrent concurrent stacks from distinct worktrees"
    else
      plan 4 SKIPPED "only $concurrent distinct worktrees; item 4 needs 3"
    fi
  fi
  if phase_selected 5; then
    if command -v uv >/dev/null 2>&1; then
      plan 5 RUN "would terminate the recorded sandbox through the Modal SDK and time the flip to exited"
    else
      plan 5 SKIPPED "uv is not on PATH, so the out-of-band terminate cannot run"
    fi
  fi
  if phase_selected 6; then
    if [ "$FEATURE_HOSTED_REAP" = present ]; then
      plan 6 RUN "clean teardown, orphan audit, and a reap proof at --older-than $PRUNE_OLDER_THAN"
    else
      plan 6 RUN "clean teardown and orphan audit; the reap proof would be SKIPPED ($FEATURE_HOSTED_REAP_WHY)"
    fi
  fi
  if phase_selected 7; then
    if doc=$(resolve_adoption_doc); then
      plan 7 RUN "adoption smoke and pin identity against ${doc#"$PRIMARY_WORKTREE"/}"
    else
      plan 7 SKIPPED "no adoption doc found in the primary worktree"
    fi
  fi
  if phase_selected 8; then
    plan 8 RUN "offline self-test of the verdict grammar, the leak scanner and this dry-run path"
  fi
  note "dry run complete; nothing was launched, mutated or torn down"
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

SELFTEST_FAILURES=0
SELFTEST_SKIPS=0
SELFTEST_TMP=""

main() {
  parse_args "$@"

  if [ "$SELF_TEST" -eq 1 ]; then
    self_test
    return $?
  fi

  preflight_common
  normalize_phases "$PHASE_SELECTOR"

  mkdir -p "$RESULTS_DIR/capture"
  VERDICT_FILE="$RESULTS_DIR/verdicts.txt"
  METRIC_FILE="$RESULTS_DIR/metrics.tsv"
  : >"$VERDICT_FILE"
  : >"$METRIC_FILE"
  : >"$RESULTS_DIR/launched-sandboxes.txt"
  {
    printf 'started_utc\t%s\n' "$(date -u +%FT%TZ)"
    printf 'binary\t%s\n' "$BINARY"
    printf 'env_prefix\t%s\n' "$ENV_PREFIX"
    printf 'phases\t%s\n' "$PHASES"
    printf 'ready_budget_seconds\t%s\n' "$READY_BUDGET_SECONDS"
    printf 'host_id\t%s\n' "$(compute_host_id)"
    printf 'worktree_count\t%s\n' "${#WORKTREES[@]}"
  } >"$RESULTS_DIR/run.tsv"

  read_identity
  if [ -n "$PIN_SHA" ] && [ -n "$BINARY_SHA" ] && [ "${PIN_SHA:0:${#BINARY_SHA}}" != "$BINARY_SHA" ]; then
    note "binary $BINARY_SHA is NOT the consuming repo's pinned ${PIN_SHA:0:12}; every measurement below describes a different build (item 7 records this as a failure)"
  fi
  probe_hosted_reap

  if [ "$DRY_RUN" -eq 1 ]; then
    dry_run_plan
    return 0
  fi

  phase_selected 1 && phase_1
  phase_selected 2 && phase_2
  phase_selected 3 && phase_3
  phase_selected 4 && phase_4
  phase_selected 5 && phase_5
  phase_selected 6 && phase_6
  phase_selected 7 && phase_7
  if phase_selected 8; then
    local selftest_rc=0
    item_begin
    ( self_test >"$RESULTS_DIR/capture/self-test.txt" 2>&1 ) || selftest_rc=$?
    case "$selftest_rc" in
      0) item_check 8 self_test PASS "the gate's own machinery self-tested clean" ;;
      3) item_check 8 self_test SKIPPED "the self-test skipped a leg, so it proved less than it claims; see capture/self-test.txt" ;;
      *) item_check 8 self_test FAIL "the gate's own self-test failed; see capture/self-test.txt" ;;
    esac
    # `[ -f "$REPOBOX_ROOT/scripts/golden-dogfood.sh" ]` tests for the file
    # currently executing, which is true by construction. The claim is that the
    # gate is *committed*, so ask git, which is the only thing that knows.
    if git -C "$REPOBOX_ROOT" ls-files --error-unmatch \
      scripts/golden-dogfood.sh docs/golden-dogfood.md >/dev/null 2>&1; then
      item_check 8 committed PASS "git tracks both scripts/golden-dogfood.sh and docs/golden-dogfood.md in this checkout"
    elif ! git -C "$REPOBOX_ROOT" rev-parse --git-dir >/dev/null 2>&1; then
      item_check 8 committed SKIPPED "this checkout is not a git repository, so whether the gate is committed cannot be read here"
    else
      item_check 8 committed FAIL "git does not track the gate alongside its runbook"
    fi
    item_end 8 "the gate is committed, and repeatable enough to test itself"
  fi

  # Teardown before the scan, so the teardown's own output is scanned too.
  drain_run_cleanup

  leak_scan "$RESULTS_DIR" "$RESULTS_DIR/leak-scan.txt"
  metric intervention_count "$INTERVENTIONS"
  metric credential_shaped_strings "$LEAK_COUNT"
  metric entropy_collateral "$ENTROPY_COLLATERAL"

  if [ "$INTERVENTIONS" -ne 0 ]; then
    verdict 0 FAIL "the run needed $INTERVENTIONS operator intervention(s); the goal statement requires zero"
  fi
  if [ "$LEAK_COUNT" -ne 0 ]; then
    verdict 0 FAIL "$LEAK_COUNT credential-shaped string(s) in this run's captured output; see leak-scan.txt"
  fi

  if [ "$SKIPPED_ITEMS" -ne 0 ] && [ "$REQUIRE_PASS" -eq 0 ]; then
    note "$SKIPPED_ITEMS item(s) were SKIPPED: this run's exit status says nothing was false, not that everything was proven. Pass --require-pass to make an unproven claim a failed run."
  fi

  emit "SUMMARY PASS=$PASSED_ITEMS FAIL=$FAILED_ITEMS SKIPPED=$SKIPPED_ITEMS LEAKS=$LEAK_COUNT INTERVENTIONS=$INTERVENTIONS RESULTS=$RESULTS_DIR"
  [ "$FAILED_ITEMS" -eq 0 ] || return 1
  if [ "$REQUIRE_PASS" -eq 1 ] && [ "$SKIPPED_ITEMS" -ne 0 ]; then
    return 1
  fi
  return 0
}

main "$@"
