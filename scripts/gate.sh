#!/bin/bash
# Quiet quality gate: one line per check, failure detail only on failure.
# Full logs: $JOTRA_GATE_LOG_DIR (default .status/gate-logs, gitignored).
# Usage: scripts/gate.sh [fmt|test|clippy|tsc|build|vitest|perf|quick]...   (default: fmt test clippy tsc build)
# perf: the editor perf gate CI runs on Linux (docs/perf-budgets.md).
# quick: fmt, clippy, tsc, the tests of the crates changed against origin/main,
#        and the vitest files related to the changed TypeScript.

cd "${CLAUDE_PROJECT_DIR:-$(git rev-parse --show-toplevel 2>/dev/null || pwd)}" || exit 1
LOG_DIR="${JOTRA_GATE_LOG_DIR:-.status/gate-logs}"
mkdir -p "$LOG_DIR"
TAIL="${JOTRA_GATE_TAIL:-25}"
STATUS=0

run_gate() {
  local name="$1"; shift
  local log="$LOG_DIR/$name.log"
  local start=$SECONDS
  if "$@" >"$log" 2>&1; then
    printf 'PASS %-7s %3ds\n' "$name" $((SECONDS - start))
  else
    STATUS=1
    printf 'FAIL %-7s %3ds  log: %s\n' "$name" $((SECONDS - start)) "$log"
    case "$name" in
      test|ctest) grep -E '^(test .* FAILED|failures:|---- .* stdout ----|thread .* panicked|error(\[E[0-9]+\])?:)' "$log" | head -n "$TAIL" ;;
      vitest|vrel) grep -E '(FAIL|✗|×|AssertionError|Error:)' "$log" | head -n "$TAIL" ;;
      clippy|build) grep -E -A4 '^(error|warning)(\[E[0-9]+\])?:' "$log" | head -n "$TAIL" ;;
      tsc)    grep -E 'error TS[0-9]+' "$log" | head -n "$TAIL" ;;
      *)      tail -n "$TAIL" "$log" ;;
    esac
  fi
}

changed_files() {
  local base
  base=$(git merge-base origin/main HEAD 2>/dev/null || git rev-parse HEAD)
  {
    git diff --name-only "$base" HEAD 2>/dev/null
    git diff --name-only HEAD 2>/dev/null
    git ls-files --others --exclude-standard 2>/dev/null
  } | sort -u
}

quick_gate() {
  local files names crates ts
  files=$(changed_files)
  run_gate fmt cargo fmt --all --check
  run_gate clippy cargo clippy --workspace --all-targets --quiet -- -D warnings
  run_gate tsc npx tsc --noEmit
  if printf '%s\n' "$files" | grep -qE '^(Cargo\.(toml|lock)|rust-toolchain\.toml)$'; then
    run_gate ctest test_gate
  else
    names=""
    while IFS= read -r f; do
      case "$f" in
        crates/*/*) c=${f#crates/}; names="$names ${c%%/*}" ;;
        src-tauri/*) names="$names jotra-tauri" ;;
      esac
    done <<<"$files"
    # shellcheck disable=SC2086
    crates=$(printf '%s\n' $names | sort -u)
    if [ -n "$crates" ]; then
      # shellcheck disable=SC2086
      run_gate ctest crates_gate $crates
    else
      printf 'SKIP ctest   no Rust crate changed\n'
    fi
  fi
  ts=$(printf '%s\n' "$files" | grep -E '^(src|demo|scripts)/.*\.(ts|tsx|mts)$' | grep -v '\.d\.ts$' | tr '\n' ' ')
  if [ -n "$(printf '%s' "$ts" | tr -d ' ')" ]; then
    # shellcheck disable=SC2086
    run_gate vrel npx vitest related --run --reporter=dot $ts
  else
    printf 'SKIP vrel    no TypeScript changed\n'
  fi
}

# shellcheck disable=SC2329
perf_gate() {
  JOTRA_PERF_GATE=1 pnpm exec vitest run src/__tests__/lib/document-counts-perf.test.ts \
    -t "counting a 50 MiB document" --disable-console-intercept \
    && pnpm exec playwright-core install --no-shell chromium \
    && JOTRA_PERF_GATE=1 node scripts/perf-editor.mjs
}

# Building the app copies the staged sidecar over target/debug/jotra, so the
# tests that run that binary go on their own, after cargo puts its build back.
# shellcheck disable=SC2329
test_gate() {
  local rc=0
  cargo test --workspace --exclude jotra-cli --quiet || rc=1
  cargo test -p jotra-cli --quiet || rc=1
  return $rc
}

# The tests of the crates named, the command's apart as in test_gate.
# shellcheck disable=SC2329
crates_gate() {
  local rc=0 cli="" others=() name
  for name in "$@"; do
    if [ "$name" = jotra-cli ]; then cli=1; else others+=(-p "$name"); fi
  done
  if [ ${#others[@]} -gt 0 ]; then
    cargo test --quiet "${others[@]}" || rc=1
  fi
  if [ -n "$cli" ]; then
    cargo test -p jotra-cli --quiet || rc=1
  fi
  return "$rc"
}

GATES=("$@")
[ ${#GATES[@]} -eq 0 ] && GATES=(fmt test clippy tsc build)

for g in "${GATES[@]}"; do
  case "$g" in
    fmt)    run_gate fmt cargo fmt --all --check ;;
    test)   run_gate test test_gate ;;
    clippy) run_gate clippy cargo clippy --workspace --all-targets --quiet -- -D warnings ;;
    tsc)    run_gate tsc npx tsc --noEmit ;;
    build)  run_gate build pnpm build ;;
    vitest) run_gate vitest npx vitest run --reporter=dot ;;
    perf)   run_gate perf perf_gate ;;
    quick)  quick_gate ;;
    *) echo "unknown gate: $g" >&2; exit 2 ;;
  esac
done
exit $STATUS
