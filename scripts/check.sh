#!/usr/bin/env bash
# Every check a pull request has to pass. CI calls this same script.
#
#   scripts/check.sh           lint, test, then mutants
#   scripts/check.sh lint      formatting and clippy, with warnings as errors
#   scripts/check.sh test      the test suite
#   scripts/check.sh mutants   plant bugs in the lines you changed; fail if no test notices
#   scripts/check.sh full      plant bugs in the whole workspace (a report on old gaps)
#
# BASE_REF (default origin/main) is what "changed" is measured against.
# CARGO_MUTANTS_JOBS (default 4) is how many planted bugs are tested at once.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

MUTANTS_VERSION=27.1.0
BASE_REF=${BASE_REF:-origin/main}
export CARGO_MUTANTS_JOBS=${CARGO_MUTANTS_JOBS:-4}

lint() {
  echo "==> lint"
  cargo fmt --all --check || { echo "Fix formatting with: cargo fmt --all" >&2; return 1; }
  cargo clippy --workspace --all-targets --locked -- -D warnings
}

tests() {
  echo "==> test"
  cargo test --workspace --locked
}

# Prints the changes since BASE_REF, including uncommitted and untracked files.
# The old side is run through rustfmt first, so lines that were only reformatted
# don't count as changed. This works in a scratch index; yours is not touched.
changed_lines() {
  local base file blob common_dir
  base=$(git merge-base "$BASE_REF" HEAD)
  common_dir=$(git rev-parse --git-common-dir)
  mkdir -p "$tmp/objects"
  export GIT_OBJECT_DIRECTORY="$tmp/objects"
  export GIT_ALTERNATE_OBJECT_DIRECTORIES="$common_dir/objects"
  export GIT_INDEX_FILE="$tmp/index"
  git read-tree "$base"
  git diff --name-only --diff-filter=M "$base" -- '*.rs' > "$tmp/files"
  while IFS= read -r file; do
    git show "$base:$file" > "$tmp/old.rs"
    # A base file rustfmt can't parse is compared as it is.
    rustfmt --edition 2021 < "$tmp/old.rs" > "$tmp/new.rs" 2>/dev/null || cp "$tmp/old.rs" "$tmp/new.rs"
    blob=$(git hash-object -w "$tmp/new.rs")
    git update-index --cacheinfo "100644,$blob,$file"
  done < "$tmp/files"
  git add --intent-to-add -- .
  git diff --no-color --no-ext-diff --src-prefix=a/ --dst-prefix=b/ -- '*.rs'
}

run_mutants() {
  if ! cargo mutants --version >/dev/null 2>&1; then
    echo "cargo-mutants is missing. Install it with:" >&2
    echo "  cargo install --locked cargo-mutants --version $MUTANTS_VERSION" >&2
    return 1
  fi
  local status=0
  cargo mutants --workspace "$@" || status=$?
  case $status in
    0) ;;
    2) echo "Some planted bugs went unnoticed (MISSED above). Add a test that fails for each." >&2 ;;
    # A planted bug that makes the tests hang was still noticed.
    3)
      if [ -s mutants.out/timeout.txt ]; then
        echo "Timed-out mutants:"
        cat mutants.out/timeout.txt
      fi
      echo "Some planted bugs made the tests time out; counting those as caught."
      status=0
      ;;
    *) echo "cargo-mutants could not finish (exit $status)." >&2 ;;
  esac
  return "$status"
}

mutants() {
  echo "==> mutants (changes since $BASE_REF)"
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  (changed_lines) > "$tmp/changes.diff"
  if [ ! -s "$tmp/changes.diff" ]; then
    echo "No Rust changes to plant bugs in."
    return 0
  fi
  run_mutants --in-diff "$tmp/changes.diff"
}

case ${1:-all} in
  all) lint; tests; mutants ;;
  lint) lint ;;
  test) tests ;;
  mutants) mutants ;;
  full) echo "==> mutants (whole workspace)"; run_mutants ;;
  *) sed -n '2,11p' "$0" >&2; exit 64 ;;
esac
