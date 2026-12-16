# SPDX-License-Identifier: AGPL-3.0-or-later
"""Loads and validates a load-test scenario for run.sh.

Usage: python3 -I scenario.py <scenario> <lang>   prints `NAME=value` shell assignments
       python3 -I scenario.py --list              lists the scenarios

A scenario is a flat `key: value` file (`#` starts a comment) next to this script. Errors go to
stderr with exit status 2, so `run.sh` stops before it builds or starts anything.

`extends: <name>` inherits every key of another file; a key in the child replaces the parent's
value as a whole (comma lists are not merged). Files named `base-*` hold shared keys only and
cannot be run. `retired_by: <name>` keeps a scenario runnable but lists it as superseded.
"""
import pathlib
import re
import shlex
import sys

HERE = pathlib.Path(__file__).resolve().parent
LANGS = ["rust-embedded", "rust-wasm", "go", "typescript", "python"]
KINDS = [
    "echo", "kv", "spawn", "ws-connections", "ws-capacity", "actor-capacity", "max-actors", "bench",
]
BASE_PREFIX = "base-"
MAX_EXTENDS_DEPTH = 4
BENCH_SECTIONS = ["footprint", "tell", "ask", "idempotency", "outbox", "process-group", "elastic-pool", "shard-group"]
DURATION = re.compile(r"[1-9][0-9]*[smh]")
# Kinds that only spawn plain or virtual actors; the other actor kinds exist for echo scenarios.
SPAWN_KINDS = {"actor-capacity", "max-actors"}
ACTORS = ["regular", "virtual", "durable", "durable-mailbox"]
EMBEDDED_ONLY_ACTORS = {"durable", "durable-mailbox"}
OPS = ["ask", "tell"]
# The footprint levels of every run; also the pre-run measurement `run.sh` makes (FOOTPRINT_LEVELS).
FOOTPRINT_LEVELS = "1000,10000,50000"
# key -> (shell variable, default)
FIELDS = {
    "description": ("SCENARIO_DESCRIPTION", ""),
    "kind": (None, None),
    "extends": (None, None),
    "retired_by": (None, None),
    "op": ("OP", "ask"),
    "actor": ("ACTOR_KINDS", "regular"),
    "vus": ("VUS", "100"),
    "duration": ("DURATION", "2m"),
    "work": ("WORK_LIST", "0"),
    "mem_limit_mb": ("MEM_LIMIT_MB", "8192"),
    "bench_sections": ("BENCH_SECTIONS", "footprint,tell,ask,idempotency,outbox"),
    "bench_messages": ("BENCH_MESSAGES", "200000"),
    "bench_actors": ("BENCH_ACTORS", FOOTPRINT_LEVELS),
    "langs": (None, None),
}


def fail(message):
    print(f"scenario: {message}", file=sys.stderr)
    sys.exit(2)


def names():
    """Runnable scenarios: every file except the `base-*` ones."""
    return sorted(p.stem for p in HERE.glob("*.yaml") if not p.stem.startswith(BASE_PREFIX))


def parse(path):
    values = {}
    for number, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.split(" #")[0].strip() if not raw.lstrip().startswith("#") else ""
        if not line:
            continue
        key, sep, value = line.partition(":")
        if not sep:
            fail(f"{path.name}:{number}: expected `key: value`")
        key, value = key.strip(), value.strip().strip('"')
        if key not in FIELDS:
            fail(f"{path.name}:{number}: unknown key `{key}` (known: {', '.join(FIELDS)})")
        values[key] = value
    return values


def resolve(name, chain=()):
    """Keys of `name` over the keys of the scenarios it extends, nearest ancestor last."""
    path = HERE / f"{name}.yaml"
    if not path.exists():
        fail(f"{chain[-1]}.yaml: extends unknown scenario {name!r}" if chain else f"unknown scenario {name!r}")
    if name in chain:
        fail(f"{path.name}: extends cycle {' -> '.join(chain + (name,))}")
    if len(chain) > MAX_EXTENDS_DEPTH:
        fail(f"{path.name}: extends chain deeper than {MAX_EXTENDS_DEPTH}: {' -> '.join(chain + (name,))}")
    values = parse(path)
    parent = values.pop("extends", None)
    if parent is None:
        return values
    return {**resolve(parent, chain + (name,)), **values}


def check_positive_ints(path, key, value, allow_empty=False):
    items = [item.strip() for item in value.split(",")]
    if allow_empty and value == "":
        return
    if not all(item.isdigit() and int(item) > 0 for item in items):
        fail(f"{path.name}: {key} must be positive integers, got {value!r}")


def check_list(what, value, allowed, path):
    items = [item.strip() for item in value.split(",") if item.strip()]
    bad = [item for item in items if item not in allowed]
    if not items or bad:
        fail(f"{path.name}: {what} {bad or value!r} not in {allowed}")
    return items


def load(name, lang):
    if lang not in LANGS:
        fail(f"--lang {lang!r} is not one of {LANGS}")
    path = HERE / f"{name}.yaml"
    if name.startswith(BASE_PREFIX):
        fail(f"{path.name} is a base for `extends` and cannot be run; available: {', '.join(names())}")
    if not path.exists():
        fail(f"unknown scenario {name!r}; available: {', '.join(names())}")
    values = resolve(name)
    kind = values.get("kind", "")
    if kind not in KINDS:
        fail(f"{path.name}: kind {kind!r} not in {KINDS}")
    allowed = check_list("langs", values.get("langs", ",".join(LANGS)), LANGS, path)
    if lang not in allowed:
        fail(f"scenario {name!r} runs only on {allowed}, not {lang}")
    merged = {key: values.get(key, default) for key, (_, default) in FIELDS.items() if default is not None}
    check_list("op", merged["op"], OPS, path)
    kinds = check_list("actor", merged["actor"], ACTORS, path)
    if lang != "rust-embedded" and EMBEDDED_ONLY_ACTORS & set(kinds):
        fail(f"{path.name}: actor kinds {sorted(EMBEDDED_ONLY_ACTORS & set(kinds))} exist only on rust-embedded")
    if kind in SPAWN_KINDS and not set(kinds) <= {"regular", "virtual"}:
        fail(f"{path.name}: {kind} spawns only regular and virtual actors, got {kinds}")
    for key in ("vus", "mem_limit_mb", "bench_messages", "bench_actors"):
        check_positive_ints(path, key, merged[key])
    if not DURATION.fullmatch(merged["duration"]):
        fail(f"{path.name}: duration must look like 30s, 2m or 1h, got {merged['duration']!r}")
    check_list("bench_sections", merged["bench_sections"], BENCH_SECTIONS, path)
    if not all(w.strip().isdigit() for w in merged["work"].split(",")):
        fail(f"{path.name}: work must be integers, got {merged['work']!r}")
    out = {"SCENARIO": name, "MODE": kind, "FOOTPRINT_LEVELS": FOOTPRINT_LEVELS}
    for key, (var, _) in FIELDS.items():
        if var:
            out[var] = merged[key]
    return out


def main(argv):
    if argv[1:2] == ["--list"]:
        for name in names():
            values = resolve(name)
            note = f" (retired: use {values['retired_by']})" if "retired_by" in values else ""
            print(f"  {name:24} {values.get('description', '')}{note}")
        return
    if len(argv) != 3:
        fail("usage: scenario.py <scenario> <lang> | --list")
    for var, value in load(argv[1], argv[2]).items():
        print(f"{var}={shlex.quote(value)}")


if __name__ == "__main__":
    main(sys.argv)
