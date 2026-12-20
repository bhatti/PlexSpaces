#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Checks that the tools needed to build and run the load-test guests are installed, and prints
# every missing one with its install command (instead of failing on the first, minutes into a run).
#
# USAGE: load-test/scripts/check_toolchains.sh [LANG...]
#   LANG: rust-embedded rust-wasm go typescript python   (default: all five)
# Exit status: 0 when everything needed is present, 1 otherwise.

set -uo pipefail

LANGS=("$@")
[[ ${#LANGS[@]} -eq 0 ]] && LANGS=(rust-embedded rust-wasm go typescript python)

missing=0
need() { # need <description> <check-command...> -- <install hint>
  local what="$1"; shift
  local check=()
  while [[ "$1" != "--" ]]; do check+=("$1"); shift; done
  shift
  if "${check[@]}" >/dev/null 2>&1; then
    printf '  ok       %s\n' "$what"
  else
    printf '  MISSING  %s\n           install: %s\n' "$what" "$*"
    missing=1
  fi
}
has_target() { rustup target list --installed 2>/dev/null | grep -qx "$1"; }
has_py_module() { python3 -c "import $1" 2>/dev/null; }

echo "toolchains for: ${LANGS[*]}"
need "k6" command -v k6 -- "macOS: brew install k6 | Linux: https://k6.io/docs/get-started/installation/"
need "node" command -v node -- "https://nodejs.org (20+)"
need "python3 (summary table)" command -v python3 -- "your package manager"
need "cargo" command -v cargo -- "https://rustup.rs"

for lang in "${LANGS[@]}"; do
  echo "[$lang]"
  case "$lang" in
    rust-embedded) ;;
    rust-wasm)
      need "rust target wasm32-wasip1" has_target wasm32-wasip1 -- "rustup target add wasm32-wasip1"
      need "wasm-tools" command -v wasm-tools -- "cargo install wasm-tools"
      ;;
    go)
      need "tinygo" command -v tinygo -- "macOS: brew install tinygo | https://tinygo.org/getting-started/install/"
      need "go" command -v go -- "https://go.dev/dl/"
      need "wasm-tools" command -v wasm-tools -- "cargo install wasm-tools"
      need "wasm-opt (binaryen)" command -v wasm-opt -- "macOS: brew install binaryen | apt install binaryen"
      ;;
    typescript)
      need "jco" command -v jco -- "npm install -g @bytecodealliance/jco @bytecodealliance/componentize-js"
      ;;
    python)
      need "componentize-py" command -v componentize-py -- "pip install componentize-py"
      need "plexspaces Python SDK" has_py_module plexspaces -- "pip install -e sdks/python"
      ;;
    *) echo "  unknown language: $lang"; missing=1 ;;
  esac
done

[[ $missing -eq 0 ]] && echo "all present" || echo "fix the MISSING items above, then run again"
exit $missing
