#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
cd "$root"
mode=${1:-rendering}
if [[ $# -gt 0 ]]; then shift; fi
case "$mode" in
  rendering) [[ $# -eq 0 ]] || { printf 'rendering accepts PHI_BENCH_ITERATIONS, not arguments\n' >&2; exit 2; } ;;
  input) command -v python3 >/dev/null || { printf 'python3 is required\n' >&2; exit 1; } ;;
  -h|--help) printf 'usage: %s [rendering|input [INPUT_OPTIONS...]]\n' "$0"; exit 0 ;;
  *) printf 'unknown benchmark: %s\n' "$mode" >&2; exit 2 ;;
esac
logs=$(mktemp -d /tmp/phi-tui-benchmark-XXXXXX)
printf 'benchmark logs: %s\n' "$logs"
{
  git rev-parse HEAD
  rustc --version
  git status --short
} > "$logs/build-context.txt"
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
if [[ "$mode" == rendering ]]; then
  cargo bench -p phi-tui --bench rendering --profile dev 2> "$logs/build.log" | tee "$logs/rendering.csv"
else
  binary_supplied=0
  for argument in "$@"; do
    case "$argument" in
      --binary|--binary=*) binary_supplied=1 ;;
      -h|--help) python3 phi-tui/benches/input_latency.py --help; exit 0 ;;
    esac
  done
  if [[ "$binary_supplied" -eq 0 ]]; then
    cargo build -p phi-interactive --bin phi > "$logs/build.log" 2>&1
    target_dir=${CARGO_TARGET_DIR:-target}
    [[ "$target_dir" == /* ]] || target_dir="$root/$target_dir"
    set -- --binary "$target_dir/debug/phi" "$@"
  fi
  python3 phi-tui/benches/input_latency.py "$@" | tee "$logs/input.log"
fi
