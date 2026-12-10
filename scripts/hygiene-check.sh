#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
#
# Read-only hygiene gate: one command for the long-function, removed-name and
# test-determinism checks. It never writes to the repository and never runs
# cargo (see --clippy).
#
# Usage (from the repo root):
#   scripts/hygiene-check.sh                 # all checks, details + summary
#   scripts/hygiene-check.sh --summary       # counts only
#   scripts/hygiene-check.sh --check fn-length --check spdx
#   scripts/hygiene-check.sh --clippy        # print the exact clippy command for
#                                            # the authoritative too_many_lines list
#   scripts/hygiene-check.sh crates/node     # restrict Rust checks to a path
#   scripts/hygiene-check.sh --blocking      # the gate (`make hygiene`): exit 1 only for the
#                                            # BLOCKING_CHECKS below; the other checks print
#                                            # their counts and never fail the run
#   scripts/hygiene-check.sh --self-test     # run the checks against fixture sources in a
#                                            # temporary directory (positive, negative,
#                                            # comma-continuation, `#[cfg(test)] fn`, gate)
#
# Decision: the gate blocks on the checks whose backlog is empty (new-without-auth, spdx,
# allow-no-reason, eprintln, doc-links, bare-is-err) and only reports the counts of the others
# (fn-length, test-time, removed-names). A check moves into BLOCKING_CHECKS when its backlog
# clears, so the gate tightens one check at a time. Rejected alternative: blocking on everything
# at once (the backlogs of the long-function and test-time sweeps are open work, so the gate
# would be red from the first run and be ignored).
#
# Checks (name -> rule):
#   fn-length        function with more than 60 code lines (blank/comment lines are
#                    free, like clippy; brace counting heuristic, so
#                    clippy::too_many_lines stays authoritative, see --clippy)
#   removed-names    removed identifiers (NAMES below) reappearing anywhere
#   test-time        sleep / Instant::now / SystemTime::now in test code
#   bare-is-err      assert!(x.is_err()) or assert!(x.is_err(), "msg") without checking the
#                    failure kind (a message does not pin the kind either)
#   allow-no-reason  #[allow(...)] without a comment on the same or previous line
#   eprintln         eprintln! in non-test code (crates/cli is exempt: user output)
#   new-without-auth  a context built without the caller's grant (`new_without_auth`,
#                    `system_admin()`, `RequestContext::internal()`) in non-test code under
#                    crates/{services,dashboard,blob,node,scheduler,wasm-runtime,application,
#                    actor,channel,workflow,keyvalue,cli}/src, unless the same line or the
#                    comment block just above it holds "system-scope: <reason>" (an operation
#                    outside any tenant) or "tenant-source: <where the tenant comes from>" (a
#                    context scoped from a stored row or a verified claim). Both count only
#                    inside a `//` comment and only with a non-empty reason. The comment covers
#                    the one statement it precedes: it ends where the statement's brackets close
#                    (so a call on a later line of a multi-line statement is covered, and the
#                    next statement is not). Such a context built while serving a request is a
#                    namespace bypass.
#   spdx             .rs file without the AGPL SPDX header in its first 5 lines
#   doc-links        relative markdown links whose target file does not exist
#                    (anchors are not verified)
#
# Heuristics: "test code" is a whole file under tests/ or named tests.rs,
# *_tests.rs, test_*.rs, or a `mod name { .. }` directly preceded by
# `#[cfg(test)]` (also `cfg(all(test, ..))` and `cfg(any(test, ..))`), up to its closing brace;
# the same for a `fn` or `impl` carrying the attribute.
# Generated code (generated/, target/, node_modules/) is skipped everywhere.
# Exit status: 0 when no findings, 1 when there are findings, 2 on a usage error or when a
# tool the check relies on failed (a failed scan is never reported as clean).

set -u
set -o pipefail

SUMMARY_ONLY=0
SELECTED=""
RUST_PATHS=""
SHOW_CLIPPY=0
BLOCKING_MODE=0
SELF_TEST=0
KNOWN_CHECKS="fn-length removed-names test-time bare-is-err allow-no-reason eprintln \
new-without-auth spdx doc-links"
# The checks whose findings fail a `--blocking` run; the others only report their counts.
BLOCKING_CHECKS="new-without-auth spdx allow-no-reason eprintln doc-links bare-is-err"
SELF="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"

while [ $# -gt 0 ]; do
  case "$1" in
    --summary) SUMMARY_ONLY=1 ;;
    --blocking) BLOCKING_MODE=1 ;;
    --self-test) SELF_TEST=1 ;;
    --check)
      if [ $# -lt 2 ]; then echo "--check needs a check name" >&2; exit 2; fi
      shift
      case " $KNOWN_CHECKS " in
        *" $1 "*) SELECTED="$SELECTED $1" ;;
        *) echo "unknown check: $1 (known: $KNOWN_CHECKS)" >&2; exit 2 ;;
      esac ;;
    --clippy) SHOW_CLIPPY=1 ;;
    -h|--help) sed -n '2,/^set -u$/{/^set -u$/!p;}' "$0"; exit 0 ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *)
      # Normalise to a repository-relative path without "./" or a trailing "/", so that the
      # request-path rules match however the path was written.
      p="$1"
      case "$p" in
        "$PWD") p="." ;;
        "$PWD"/*) p="${p#"$PWD"/}" ;;
        /*) echo "path outside the repository: $1" >&2; exit 2 ;;
      esac
      while [ "${p#./}" != "$p" ]; do p="${p#./}"; done
      while [ "${p%/}" != "$p" ] && [ "$p" != "/" ]; do p="${p%/}"; done
      [ -z "$p" ] && p="."
      if [ ! -e "$p" ]; then echo "no such path: $1" >&2; exit 2; fi
      RUST_PATHS="$RUST_PATHS $p" ;;
  esac
  shift
done

# --- Self-test: the checks against fixture sources ---------------------------
# Runs this script in temporary fixture trees (never in the repository) and compares what it
# reports with what the fixtures are built to provoke. A check that silently found nothing would
# otherwise pass the gate.
self_test() {
  local tmp dir got expected out rc failed=0
  tmp=$(mktemp -d) || { echo "self-test: cannot create a temporary directory" >&2; return 2; }
  trap 'rm -rf "$tmp"' RETURN

  # 1. new-without-auth: positive, negative, comma continuation, match arm, `#[cfg(test)] fn`.
  dir="$tmp/scan"
  mkdir -p "$dir/crates/services/src"
  : > "$dir/Cargo.toml"
  cat > "$dir/crates/services/src/cases.rs" <<'EOF'
// SPDX-License-Identifier: AGPL-3.0-or-later
fn positive() {
    let c = RequestContext::new_without_auth(t, n);
}

fn negative_comment_above() {
    // system-scope: startup publication
    let c = RequestContext::new_without_auth(t, n);
}

fn negative_same_line() {
    let c = RequestContext::system_admin(); // tenant-source: verified claim
}

fn marker_without_reason() {
    // system-scope:
    let c = RequestContext::new_without_auth(t, n);
}

fn comma_continuation() {
    // tenant-source: the row's tenant
    let c = build(
        first,
        RequestContext::new_without_auth(t, n),
        last,
    );
    let d = RequestContext::new_without_auth(t, n);
}

fn match_arm() {
    // system-scope: sweep
    let c = match kind {
        A => RequestContext::new_without_auth(t, n),
        B => RequestContext::system_admin(),
    };
    let d = RequestContext::system_admin();
}

#[cfg(test)]
fn test_only_helper() {
    let c = RequestContext::new_without_auth(t, n);
}

fn production_after_test_helper() {
    let c = RequestContext::internal();
}
EOF
  got=$(cd "$dir" && bash "$SELF" --check new-without-auth crates \
    | grep '^crates/' | sed 's/^\([^:]*:[0-9]*\):.*/\1/' | sort -t: -k2,2n) || true
  expected="crates/services/src/cases.rs:3
crates/services/src/cases.rs:17
crates/services/src/cases.rs:27
crates/services/src/cases.rs:36
crates/services/src/cases.rs:45"
  if [ "$got" != "$expected" ]; then
    echo "self-test FAILED: new-without-auth fixture" >&2
    printf 'expected:\n%s\ngot:\n%s\n' "$expected" "$got" >&2
    failed=1
  fi

  # 1b. bare-is-err: every form that asserts only that a call failed, in test code only.
  dir="$tmp/iserr"
  mkdir -p "$dir/crates/lib/src" "$dir/crates/lib/tests"
  : > "$dir/Cargo.toml"
  cat > "$dir/crates/lib/tests/forms.rs" <<'EOF'
// SPDX-License-Identifier: AGPL-3.0-or-later
fn flagged() {
    assert!(x.is_err());
    assert!(svc.download(&ctx, "x").await.is_err());
    assert!(
        svc.download(&ctx, "x")
            .await
            .is_err()
    );
    assert!(x.is_err(), "message");
    assert!(x.is_ok() == false);
    assert!(!x.is_ok());
    assert!(f::<A, B>(y).is_err());
    assert!(a.is_ok()); assert!(b.is_err());
    assert_eq!(x.is_err(), true);
    assert_eq!(x.is_ok(), false, "message");
    assert!(
        x.is_err(),
        "message {}",
        y
    );
}

fn not_flagged() {
    assert!(x.is_err() && text.contains("a"));
    assert!(matches!(x, Err(E::A)));
    assert!(x.is_ok());
    assert_eq!(x.is_err(), other);
    let e = x.expect_err("message");
    // assert!(x.is_err());
}
EOF
  printf '%s\nfn p() { assert!(x.is_err()); }\n#[cfg(test)]\nmod tests {\n    fn t() {\n        assert!(y.is_err());\n    }\n}\n' \
    '// SPDX-License-Identifier: AGPL-3.0-or-later' > "$dir/crates/lib/src/mixed.rs"
  got=$(cd "$dir" && bash "$SELF" --check bare-is-err crates \
    | grep '^crates/' | sed 's/^\([^:]*:[0-9]*\):.*/\1/' | sort) || true
  expected="crates/lib/src/mixed.rs:6
crates/lib/tests/forms.rs:10
crates/lib/tests/forms.rs:11
crates/lib/tests/forms.rs:12
crates/lib/tests/forms.rs:13
crates/lib/tests/forms.rs:14
crates/lib/tests/forms.rs:15
crates/lib/tests/forms.rs:16
crates/lib/tests/forms.rs:17
crates/lib/tests/forms.rs:3
crates/lib/tests/forms.rs:4
crates/lib/tests/forms.rs:5"
  if [ "$got" != "$expected" ]; then
    echo "self-test FAILED: bare-is-err fixture" >&2
    printf 'expected:\n%s\ngot:\n%s\n' "$expected" "$got" >&2
    failed=1
  fi

  # 2. The gate: report-only checks never fail a --blocking run, a blocking check does.
  dir="$tmp/gate"
  mkdir -p "$dir/crates/lib/src" "$dir/crates/lib/tests" "$dir/docs" "$dir/examples" "$dir/sdks"
  : > "$dir/Cargo.toml"; : > "$dir/README.md"
  printf '%s\nfn ok() {}\n' '// SPDX-License-Identifier: AGPL-3.0-or-later' \
    > "$dir/crates/lib/src/ok.rs"
  printf '%s\nfn t() { std::thread::sleep(d); }\n' \
    '// SPDX-License-Identifier: AGPL-3.0-or-later' > "$dir/crates/lib/tests/t.rs"
  out=$(cd "$dir" && bash "$SELF" --blocking crates); rc=$?
  if [ "$rc" -ne 0 ] || ! printf '%s\n' "$out" | grep -q 'test-time.*(1) \[report only\]'; then
    echo "self-test FAILED: --blocking must only report test-time (rc=$rc)" >&2
    printf '%s\n' "$out" >&2
    failed=1
  fi
  printf '%s\nfn t() { assert!(x.is_err()); }\n' \
    '// SPDX-License-Identifier: AGPL-3.0-or-later' > "$dir/crates/lib/tests/t.rs"
  out=$(cd "$dir" && bash "$SELF" --blocking crates); rc=$?
  if [ "$rc" -ne 1 ] || printf '%s\n' "$out" | grep -q 'bare-is-err.*\[report only\]'; then
    echo "self-test FAILED: --blocking must fail on a bare is_err assert (rc=$rc)" >&2
    printf '%s\n' "$out" >&2
    failed=1
  fi
  printf '%s\nfn t() {}\n' '// SPDX-License-Identifier: AGPL-3.0-or-later' > "$dir/crates/lib/tests/t.rs"
  printf 'fn no_header() {}\n' > "$dir/crates/lib/src/bad.rs"
  out=$(cd "$dir" && bash "$SELF" --blocking crates); rc=$?
  if [ "$rc" -ne 1 ] || ! printf '%s\n' "$out" | grep -q 'crates/lib/src/bad.rs:1'; then
    echo "self-test FAILED: --blocking must fail on a missing SPDX header (rc=$rc)" >&2
    printf '%s\n' "$out" >&2
    failed=1
  fi

  if [ "$failed" -eq 0 ]; then echo "hygiene self-test: ok"; fi
  return "$failed"
}

if [ "$SELF_TEST" = 1 ]; then
  self_test
  exit $?
fi

if [ ! -f Cargo.toml ] || [ ! -d crates ]; then
  echo "run from the repository root" >&2
  exit 2
fi

if [ "$SHOW_CLIPPY" = 1 ]; then
  cat <<'EOF'
Authoritative long-function list (a cargo job: run it alone, never in parallel):
  env -u PLEXSPACES_DISABLE_AUTH -u PLEXSPACES_JWT_SECRET CARGO_BUILD_JOBS=3 \
    cargo clippy --workspace --all-targets -- -A clippy::all -W clippy::too_many_lines
The threshold (60) comes from clippy.toml.
EOF
  exit 0
fi

[ -z "$RUST_PATHS" ] && RUST_PATHS="crates db src tests"

want() {
  [ -z "$SELECTED" ] && return 0
  case " $SELECTED " in *" $1 "*) return 0 ;; esac
  return 1
}

# Every Rust source outside generated/build directories.
rust_files() {
  # shellcheck disable=SC2086
  find $RUST_PATHS -name '*.rs' \
    -not -path '*/target/*' -not -path '*/generated/*' -not -path '*/node_modules/*' | sort
}

TOTAL=0
is_blocking() { case " $BLOCKING_CHECKS " in *" $1 "*) return 0 ;; esac; return 1; }
report() { # name title lines
  local name="$1" title="$2" lines="$3" n
  if [ -z "$lines" ]; then n=0; else n=$(printf '%s\n' "$lines" | wc -l | tr -d ' '); fi
  # In the gate a check outside BLOCKING_CHECKS only reports its count.
  if [ "$BLOCKING_MODE" = 1 ] && ! is_blocking "$name"; then
    printf '== %s: %s (%s) [report only]\n' "$name" "$title" "$n"
    return
  fi
  TOTAL=$((TOTAL + n))
  printf '== %s: %s (%s)\n' "$name" "$title" "$n"
  if [ "$SUMMARY_ONLY" = 0 ] && [ "$n" -gt 0 ]; then printf '%s\n' "$lines"; fi
}

# --- Rust per-file scan (one awk pass for the line-based checks) -------------
AWK_PROG='
function strip(s) {
  gsub(/"([^"\\]|\\.)*"/, "\"\"", s)
  gsub(/\047(\\.|[^\047\\])\047/, "\047\047", s)
  sub(/\/\/.*/, "", s)
  return s
}
function is_test_path(p) {
  return (p ~ /\/tests\// || p ~ /\/tests\.rs$/ || p ~ /_tests\.rs$/ || p ~ /\/test_[^\/]*\.rs$/ ||
          p ~ /\/conformance\.rs$/)
}
# Request-handling production code: the crates whose code runs for a caller, plus the actor
# crate process-group helpers. Startup, shutdown and background code lives under the system
# scope on purpose and carries a "system-scope:" comment where it builds one here.
function is_request_path(p) {
  return (p ~ /^crates\/(services|dashboard|blob|node|scheduler|wasm-runtime)\/src\// ||
          p ~ /^crates\/(application|actor|channel|workflow|keyvalue|cli)\/src\//)
}
# `#[cfg(test)]`, `#[cfg(all(test, ..))]`, `#[cfg(any(.., test))]`, but not `not(test)`.
function is_cfg_test_attr(s) {
  return (s ~ /^[ \t]*#\[cfg\(/ && s !~ /not\(/ && s ~ /[(, \t]test[,)]/)
}
# An item that opens a region: `mod`, `fn` or `impl` with optional visibility and qualifiers.
function is_region_item(s) {
  return (s ~ /^[ \t]*(pub(\([a-z]+\))?[ \t]+)?((async|const|unsafe)[ \t]+)*(mod|fn|impl)[ \t<]/)
}
function brace_delta(s,   i, n, c, d) {
  n = length(s); d = 0
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c == "{") d++
    else if (c == "}") d--
  }
  return d
}
# Net opening of all bracket kinds on a line (strings and comments are already stripped).
function bracket_delta(s,   i, n, c, d) {
  n = length(s); d = 0
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (c == "{" || c == "(" || c == "[") d++
    else if (c == "}" || c == ")" || c == "]") d--
  }
  return d
}
# The text between the parentheses of one `assert!(...)` (strings already stripped to "", lines
# joined by one space) asserts only that a call failed: it ends in `.is_err()`, in
# `.is_ok() == false`, or is a negated `.is_ok()`, with or without a trailing message.
function bare_assert(body) {
  gsub(/[ \t]+/, " ", body)
  return (body ~ /\.is_err\(\) ?,? ?$/ || body ~ /\.is_err\(\) ?, ?""/ ||
          body ~ /\.is_ok\(\) ?== ?false ?,? ?$/ || body ~ /\.is_ok\(\) ?== ?false ?, ?""/ ||
          body ~ /^ ?![^=].*\.is_ok\(\) ?,? ?$/ || body ~ /^ ?![^=].*\.is_ok\(\) ?, ?""/ ||
          body ~ /\.is_err\(\) ?, ?true ?,? ?$/ || body ~ /\.is_err\(\) ?, ?true ?, ?""/ ||
          body ~ /\.is_ok\(\) ?, ?false ?,? ?$/ || body ~ /\.is_ok\(\) ?, ?false ?, ?""/)
}
# Feed one code line to the `assert!(` scanner. A statement may span lines (the receiver, the
# `.await` and the `.is_err()` each on their own line) and a line may hold several, so the
# state (acc_on, acc, acc_depth) lives across calls and is reset at the start of each file.
function scan_asserts(s, line_no, line_trim,   rest, n, i, c) {
  rest = s
  while (1) {
    if (!acc_on) {
      if (!match(rest, /(^|[^A-Za-z0-9_])assert(_eq)?!\(/)) return
      rest = substr(rest, RSTART + RLENGTH)
      acc_on = 1; acc = ""; acc_depth = 1; acc_line = line_no; acc_first = line_trim
    } else {
      acc = acc " "
    }
    n = length(rest)
    for (i = 1; i <= n; i++) {
      c = substr(rest, i, 1)
      if (c == "(" || c == "[" || c == "{") acc_depth++
      else if (c == ")" || c == "]" || c == "}") {
        acc_depth--
        if (acc_depth == 0) {
          if (bare_assert(acc)) print "bare-is-err|" path ":" acc_line ": " acc_first
          acc_on = 0; rest = substr(rest, i + 1)
          break
        }
      }
      acc = acc c
    }
    if (acc_on) return
  }
}
# A context built without the caller grant.
function is_unscoped(c) {
  return (c ~ /new_without_auth([^A-Za-z0-9_]|$)/ || c ~ /(^|[^A-Za-z0-9_])system_admin\(\)/ ||
          c ~ /RequestContext::internal\(\)/)
}
FNR == 1 {
  infn = 0; in_region = 0; pending = 0; prev = ""; sysscope = 0; sdepth = 0; acc_on = 0
  path = FILENAME; sub(/^\.\//, "", path)
  file_is_test = is_test_path(path)
  if ($0 !~ /SPDX-License-Identifier: AGPL-3.0-or-later/) spdx_missing[path] = 1
}
FNR <= 5 && /SPDX-License-Identifier: AGPL-3.0-or-later/ { delete spdx_missing[path] }
{
  raw = $0
  code = strip(raw)
  trimmed = raw; sub(/^[ \t]+/, "", trimmed)
  is_comment = (trimmed ~ /^\/\//)

  # A test region is the item (`mod name {`, `fn`, `impl`) directly after a cfg(test) attribute
  # (other attributes, blank and comment lines may sit between), up to the matching closing
  # brace of its body (or the `;` of a body-less item).
  if (!in_region) {
    if (is_cfg_test_attr(raw)) pending = 1
    else if (pending && !is_comment && trimmed != "" && trimmed !~ /^#\[/) {
      if (is_region_item(code)) {
        in_region = 1; rdepth = 0; ropened = 0
      }
      pending = 0
    }
  }
  in_test = file_is_test || in_region

  # A "system-scope:" or "tenant-source:" comment with a reason covers the call on its own line
  # and the statement that follows the comment block it starts (continuation comment lines keep
  # it open).
  if (is_comment) {
    if (trimmed ~ /^\/\/.*(system-scope|tenant-source):[ \t]*[^ \t]/) {
      sysscope = 1; sdepth = 0
    }
  } else {
    if (want_noauth && !in_test && is_request_path(path) && is_unscoped(code) &&
        !sysscope && raw !~ /\/\/.*(system-scope|tenant-source):[ \t]*[^ \t]/)
      print "new-without-auth|" path ":" FNR ": " trimmed
    # The comment covers the one statement it precedes: it stays open while that statement
    # has an unclosed bracket (a multi-line call, a struct literal, a match arm in a block) and
    # ends at the line that closes it with `;` or `}`, or at a blank line.
    if (sysscope) {
      sdepth += bracket_delta(code)
      if (trimmed == "" || (sdepth <= 0 && code ~ /[;}][ \t]*$/)) sysscope = 0
    }
  }

  if (!is_comment) {
    if (want_time && in_test && code ~ /(sleep\(|Instant::now|SystemTime::now)/)
      print "test-time|" path ":" FNR ": " trimmed
    if (want_iserr && in_test) scan_asserts(code, FNR, trimmed)
    if (want_allow && code ~ /#!?\[allow\(/ && raw !~ /\/\// && prev !~ /^[ \t]*\/\//)
      print "allow-no-reason|" path ":" FNR ": " trimmed
    if (want_eprint && !in_test && path !~ /^crates\/cli\// && code ~ /eprintln!/)
      print "eprintln|" path ":" FNR ": " trimmed
  }

  if (want_fn) {
    if (!infn && !is_comment && code ~ /(^|[^A-Za-z0-9_])fn[ \t]+[A-Za-z_]/) {
      infn = 1; start = FNR; depth = 0; pdepth = 0; opened = 0
      match(code, /fn[ \t]+[A-Za-z_][A-Za-z0-9_]*/)
      fname = substr(code, RSTART + 2, RLENGTH - 2); sub(/^[ \t]+/, "", fname)
    }
    if (infn) {
      # Same metric as clippy::too_many_lines: blank and comment-only lines are free.
      if (start == FNR) cl = 0
      if (trimmed != "" && !is_comment) cl++
      n = length(code)
      for (i = 1; i <= n; i++) {
        c = substr(code, i, 1)
        if (c == "(" || c == "[") pdepth++
        else if (c == ")" || c == "]") pdepth--
        else if (c == "{") { depth++; opened = 1 }
        else if (c == "}") depth--
        else if (c == ";" && !opened && pdepth <= 0) { infn = 0; break }
        if (opened && depth == 0) {
          len = cl
          if (len > 60) print "fn-length|" path ":" start ": " fname " is " len " lines"
          infn = 0; break
        }
      }
    }
  }

  if (in_region) {
    rdepth += brace_delta(code)
    if (code ~ /\{/) ropened = 1
    if (ropened && rdepth <= 0) in_region = 0
    else if (!ropened && code ~ /;[ \t]*$/) in_region = 0
  }
  prev = raw
}
END { for (f in spdx_missing) print "spdx|" f ":1: missing AGPL SPDX header" }
'

want_flag() { want "$1" && echo 1 || echo 0; }

if want fn-length || want test-time || want bare-is-err || want allow-no-reason ||
   want eprintln || want spdx || want new-without-auth; then
  FILES=$(rust_files) || { echo "hygiene: listing the Rust sources failed" >&2; exit 2; }
  if [ -z "$FILES" ]; then
    SCAN=""
  else
    SCAN=$(printf '%s\n' "$FILES" | tr '\n' '\0' | xargs -0 awk \
      -v want_fn="$(want_flag fn-length)" -v want_time="$(want_flag test-time)" \
      -v want_iserr="$(want_flag bare-is-err)" -v want_allow="$(want_flag allow-no-reason)" \
      -v want_eprint="$(want_flag eprintln)" -v want_noauth="$(want_flag new-without-auth)" \
      "$AWK_PROG" | sort) || { echo "hygiene: the Rust scan failed" >&2; exit 2; }
  fi
  for spec in \
    "fn-length|function bodies longer than 60 lines" \
    "test-time|real clocks or sleeps in test code" \
    "bare-is-err|assert!(..is_err()) without asserting the failure kind" \
    "allow-no-reason|allow(...) without an explanatory comment" \
    "eprintln|eprintln! in non-test code (crates/cli exempt)" \
    "new-without-auth|unscoped context in request-handling code without a system-scope: or \
tenant-source: reason" \
    "spdx|missing AGPL SPDX header"; do
    name="${spec%%|*}"; title="${spec#*|}"
    want "$name" || continue
    # grep exits 1 when a check has no findings; any other status is a failure.
    lines=$(printf '%s\n' "$SCAN" | grep "^$name|"); rc=$?
    if [ "$rc" -gt 1 ]; then echo "hygiene: filtering the $name findings failed" >&2; exit 2; fi
    lines=$(printf '%s\n' "$lines" | sed "s/^$name|//")
    [ "$rc" -eq 1 ] && lines=""
    report "$name" "$title" "$lines"
  done
fi

# --- Removed names (must not reappear) --------------------------------------
if want removed-names; then
  NAMES="set_object_registry inert_object_registry should_deactivate FacetInfo probe_remote_actors \
WasmCapabilities InstantiateActor MigrateActor VmSupervisor new_simple create_default_mailbox \
create_default_channel WorkflowStorageTrait transfer_ownership ApiKey shutdown_strategy \
ApplicationController peek_overall_serving_status start_health_monitoring \
AuthenticateServiceRequest AuthenticateServiceResponse \
AuthenticateApiRequest AuthenticateApiResponse"
  hits=""
  for n in $NAMES; do
    # security.proto keeps the explanatory comment; the tracker and handoff files may name them.
    found=$(grep -rnwF "$n" . \
      --include='*.rs' --include='*.md' --include='*.proto' --include='*.yaml' \
      --include='*.yml' --include='*.toml' --include='*.py' --include='*.ts' --include='*.go' \
      --include='*.wit' --exclude-dir=target --exclude-dir=node_modules \
      --exclude-dir=generated --exclude-dir=archived_docs \
      --exclude-dir=.git --exclude-dir=dist --exclude-dir=.venv \
      --exclude=SESSION_HANDOFF.md --exclude=PROJECT_TRACKER.md --exclude=PROJECT_CONTEXT.md \
      --exclude=CLAUDE.md --exclude=AGENTS.md --exclude=security.proto)
    rc=$?
    if [ "$rc" -gt 1 ]; then echo "hygiene: searching for $n failed" >&2; exit 2; fi
    h=""
    if [ "$rc" -eq 0 ]; then
      h=$(printf '%s\n' "$found" | sed "s|^\./||; s|^\([^:]*:[0-9]*\):|\1: [$n] |")
    fi
    [ -n "$h" ] && hits="${hits}${hits:+
}${h}"
  done
  report removed-names \
    "removed identifiers reappearing (security.proto, tracker and handoff files exempt)" "$hits"
fi

# --- Markdown relative links -------------------------------------------------
if want doc-links; then
  broken=""
  MD=$(find README.md docs crates examples sdks -name '*.md' \
    -not -path '*/node_modules/*' -not -path '*/target/*' -not -path '*/.venv/*' | sort) \
    || { echo "hygiene: listing the markdown files failed" >&2; exit 2; }
  for f in $MD; do
    dir=$(dirname "$f")
    links=$(grep -noE '\]\([^)]+\)' "$f"); rc=$?
    if [ "$rc" -gt 1 ]; then echo "hygiene: reading links of $f failed" >&2; exit 2; fi
    [ "$rc" -eq 1 ] && continue
    while IFS=: read -r ln link; do
      [ -z "$link" ] && continue
      target="${link#](}"; target="${target%)}"
      case "$target" in http://*|https://*|mailto:*|\#*|"") continue ;; esac
      path="${target%%#*}"; path="${path%% *}"
      [ -z "$path" ] && continue
      [ -e "$dir/$path" ] || broken="${broken}${broken:+
}${f}:${ln}: broken link -> ${target}"
    done <<EOF
$links
EOF
  done
  report doc-links "relative markdown links to missing files" "$broken"
fi

echo
if [ "$TOTAL" -eq 0 ]; then echo "hygiene: clean"; exit 0; fi
echo "hygiene: $TOTAL finding(s)"
exit 1
