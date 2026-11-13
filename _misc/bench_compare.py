#!/usr/bin/env python3
# SPDX-License-Identifier: MIT

"""Compare the display benchmark between the working tree and another revision.

Builds the benchmark (`src/bench/display_bench.rs`) twice, from the working
tree and from REV checked out in a temporary git worktree, runs the two
alternately, and prints each case side by side::

    _misc/bench_compare.py [REV] [--runs N] [--cpus LIST]

REV defaults to `HEAD`, so uncommitted changes are measured against the commit
they sit on.

Both sides run *this* tree's benchmark: it is copied over REV's, and hooked into
REV's `src/window.rs` when REV predates it, so the workloads are the same bytes
and only the code under them differs. A REV whose internals the benchmark no
longer compiles against fails to build, and is reported as such.

Times drift by around 10% from one session to the next, so both sides are
measured in one session, alternating, and each case keeps its minimum over the
runs. Code placement alone moves tight loops by a similar amount between two
builds of the same source, which alternating cannot remove, so a time difference
under that is noise unless the instruction counts agree with it. The counts
(`kinstr`, single-threaded cases only) barely move between runs.

Each case's last frame is checksummed on both sides, and a case where the two
differ is marked: an optimization that changes pixels changes behaviour.

Load from anything else on the machine, and the scheduler moving the thread
between cores that do not share a cache, add more noise than either. `--cpus`
pins the runs (not the builds) with `taskset`; with `STRS_BENCH_WORKERS=0` and
a single CPU this gives the steadiest times.

`CARGO_FEATURE_ARGS` holds the feature arguments for both builds, so the two
sides are built alike; `make bench_compare` sets it from `CARGO_FEATURES_OFF`.

The `STRS_BENCH_*` variables narrow the cases, as for `make bench`; the default
set takes over a minute a run. REV is built into `target/bench_base`, kept
between invocations so only st-rs itself is rebuilt.
"""

__all__ = (
    "main",
)

import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

_REPO_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
_BENCH = os.path.join("src", "bench", "display_bench.rs")
_HOOK = '\n#[cfg(test)]\n#[path = "bench/display_bench.rs"]\nmod display_bench;\n'

# A case line: the label, then feed, cold, frame, p50, p99, kinstr (`-` when not
# counted), damage and the checksum of the last frame.
_CASE_RE = re.compile(
    r"^(\S+/\S+)\s+([\d.]+)\s+([\d.]+)\s+([\d.]+)\s+([\d.]+)\s+([\d.]+)\s+(\S+)\s+([\d.]+)%\s+([0-9a-f]+)$",
)

# A case's mean frame time in microseconds, thousands of instructions a frame,
# and the checksum of its last frame.
Case = tuple[float, float | None, str]


def _build(src_dir: str, target_dir: str | None) -> str | None:
    """Build the release test binary in ``src_dir``, returning its path, or None on failure."""
    env = dict(os.environ)
    if target_dir is not None:
        env["CARGO_TARGET_DIR"] = target_dir
    # Diagnostics are rendered to stderr, so the JSON on stdout is artifacts only.
    result = subprocess.run(
        [
            "cargo", "test", "--release", "--bin", "st-rs", "--no-run",
            "--message-format=json-render-diagnostics",
            *shlex.split(os.environ.get("CARGO_FEATURE_ARGS", "")),
        ],
        cwd=src_dir,
        env=env,
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        return None
    for line in result.stdout.splitlines():
        msg = json.loads(line)
        if msg.get("reason") == "compiler-artifact" and msg["profile"]["test"] and msg.get("executable"):
            exe: str = msg["executable"]
            return exe
    return None


def _run(exe: str, cpus: str | None) -> dict[str, Case]:
    """Run the benchmark once, returning its cases in the order it printed them."""
    pin = () if cpus is None else ("taskset", "--cpu-list", cpus)
    result = subprocess.run(
        [*pin, exe, "display_bench", "--ignored", "--nocapture", "--test-threads=1"],
        cwd=_REPO_DIR,
        stdout=subprocess.PIPE,
        text=True,
        check=True,
    )
    cases = {}
    for line in result.stdout.splitlines():
        if (m := _CASE_RE.match(line)) is not None:
            kinstr = m.group(7)
            cases[m.group(1)] = (float(m.group(4)), None if kinstr == "-" else float(kinstr), m.group(9))
    return cases


def _best(runs: list[dict[str, Case]]) -> dict[str, Case]:
    """Each case's minimum over the runs."""
    best: dict[str, Case] = {}
    for run in runs:
        for case, (frame, kinstr, pixels) in run.items():
            if (prev := best.get(case)) is not None:
                frame = min(frame, prev[0])
                if kinstr is not None and prev[1] is not None:
                    kinstr = min(kinstr, prev[1])
            best[case] = (frame, kinstr, pixels)
    return best


def _delta(base: float, new: float) -> str:
    return "{:+.1f}%".format((new - base) / base * 100.0) if base > 0.0 else "-"


def _report(rev: str, base_runs: list[dict[str, Case]], new_runs: list[dict[str, Case]]) -> None:
    base = _best(base_runs)
    new = _best(new_runs)
    print("Best of {:d} runs; frame times in microseconds, kinstr in thousands a frame.".format(len(new_runs)))
    print("{:<34} {:>10} {:>10} {:>7}  {:>10} {:>10} {:>7}".format(
        "case", rev[:10], "new", "delta", "kinstr", "new", "delta",
    ))
    differ = 0
    for case, (frame, kinstr, pixels) in new.items():
        if (b := base.get(case)) is None:
            continue
        if kinstr is not None and b[1] is not None:
            counts = "{:>10.1f} {:>10.1f} {:>7}".format(b[1], kinstr, _delta(b[1], kinstr))
        else:
            counts = "{:>10} {:>10} {:>7}".format("-", "-", "-")
        # The last frame's checksum: an optimization must leave it alone.
        mark = "" if pixels == b[2] else "  pixels differ"
        differ += mark != ""
        print("{:<34} {:>10.1f} {:>10.1f} {:>7}  {:s}{:s}".format(
            case, b[0], frame, _delta(b[0], frame), counts, mark,
        ))
    if differ:
        print("{:d} case(s) ended on a different frame.".format(differ))


def main() -> int:
    parser = argparse.ArgumentParser(description="Compare the display benchmark against another revision.")
    parser.add_argument("rev", nargs="?", default="HEAD", help="the revision to compare against (default HEAD)")
    parser.add_argument("--runs", type=int, default=3, help="runs of each side, alternating (default 3)")
    parser.add_argument("--cpus", help="pin the runs to these CPUs (a `taskset` list, e.g. 2 or 0-3)")
    args = parser.parse_args()

    result = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", args.rev + "^{commit}"],
        cwd=_REPO_DIR,
        stdout=subprocess.PIPE,
        text=True,
        check=False,
    )
    if result.returncode != 0:
        sys.stderr.write("not a revision: {:s}\n".format(args.rev))
        return 1
    commit = result.stdout.strip()

    tmp_dir = tempfile.mkdtemp(prefix="strs-bench-")
    worktree = os.path.join(tmp_dir, "st-rs")
    base_runs: list[dict[str, Case]] = []
    new_runs: list[dict[str, Case]] = []
    try:
        subprocess.run(["git", "worktree", "add", "--detach", "--quiet", worktree, commit], cwd=_REPO_DIR, check=True)
        # Build REV against the dependency versions this tree builds against. The
        # lock file is not tracked, so REV's checkout has none and would resolve its
        # own, putting a dependency update between the two sides.
        lock = os.path.join(_REPO_DIR, "Cargo.lock")
        if os.path.exists(lock) and not os.path.exists(os.path.join(worktree, "Cargo.lock")):
            shutil.copyfile(lock, os.path.join(worktree, "Cargo.lock"))
        # Run this tree's benchmark on both sides.
        os.makedirs(os.path.join(worktree, "src", "bench"), exist_ok=True)
        shutil.copyfile(os.path.join(_REPO_DIR, _BENCH), os.path.join(worktree, _BENCH))
        window_rs = os.path.join(worktree, "src", "window.rs")
        with open(window_rs, "r", encoding="utf-8") as fh:
            hooked = "mod display_bench;" in fh.read()
        if not hooked:
            with open(window_rs, "a", encoding="utf-8") as fh:
                fh.write(_HOOK)

        print("Building {:s} ...".format(args.rev), flush=True)
        base_exe = _build(worktree, os.path.join(_REPO_DIR, "target", "bench_base"))
        if base_exe is None:
            sys.stderr.write("could not build the benchmark at {:s}\n".format(args.rev))
            return 1
        print("Building the working tree ...", flush=True)
        new_exe = _build(_REPO_DIR, None)
        if new_exe is None:
            sys.stderr.write("could not build the benchmark in the working tree\n")
            return 1

        for i in range(args.runs):
            print("Run {:d} of {:d} ...".format(i + 1, args.runs), flush=True)
            # Swap which side goes first each run, so neither always follows the other.
            if i % 2 == 0:
                base_runs.append(_run(base_exe, args.cpus))
                new_runs.append(_run(new_exe, args.cpus))
            else:
                new_runs.append(_run(new_exe, args.cpus))
                base_runs.append(_run(base_exe, args.cpus))
    finally:
        subprocess.run(["git", "worktree", "remove", "--force", worktree], cwd=_REPO_DIR, check=False)
        subprocess.run(["git", "worktree", "prune"], cwd=_REPO_DIR, check=False)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    _report(args.rev, base_runs, new_runs)
    return 0


if __name__ == "__main__":
    sys.exit(main())
