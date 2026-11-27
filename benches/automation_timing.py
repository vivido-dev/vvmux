#!/usr/bin/env python3
"""Measure vvmux command phases with isolated local PTYs, zsh profiles, and sessions."""

import argparse
from collections import defaultdict
import contextlib
from decimal import Decimal
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile
import time


def call(binary, env, *args, stdin=None):
    """External wall latency includes process creation, readback, and reap."""
    start = time.perf_counter_ns()
    epoch = time.time_ns()
    proc = subprocess.Popen(
        [binary, *args], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, cwd=env["HOME"],
    )
    try:
        output, error = proc.communicate(stdin, timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.communicate()
        raise
    elapsed = time.perf_counter_ns() - start
    if proc.returncode:
        raise RuntimeError(f"{args[0]} exited {proc.returncode}: {error.decode()}")
    return elapsed, epoch, proc.pid, output


class Session:
    def __init__(self, binary, root, traced):
        self.binary = binary
        self.root = root
        self.trace = root / "trace.jsonl"
        self.offset = 0
        self.env = {
            "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "TERM": "xterm-256color",
            "HOME": str(root), "ZDOTDIR": str(root), "SHELL": "/bin/zsh",
            "XDG_CONFIG_HOME": str(root), "XDG_STATE_HOME": str(root / "state"),
            "XDG_RUNTIME_DIR": str(root), "LC_ALL": "C",
        }
        if traced:
            self.env.update(VVMUX_LOG_FILE=str(self.trace), VVMUX_LOG_LEVEL="trace")
        config = root / "vvmux" / "config.toml"
        config.parent.mkdir(mode=0o700)
        config.write_text('[general]\nshell = "/bin/zsh"\nmicrophone = false\n'
                          '[session]\nauto_snapshot = true\npane_history = false\n')
        marker = 'print -r -- "$VVMUX_PANE_ID $EPOCHREALTIME %s" >> "$ZDOTDIR/shell.tsv"\n'
        (root / ".zshenv").write_text("zmodload zsh/datetime\n" + marker % "entry")
        (root / ".zlogin").write_text("HISTFILE=/dev/null\n" + marker % "ready")
        self.direct = (marker % "ready").strip() + "; exec /bin/cat"

    def msg(self, *args, binary=None, stdin=None):
        return call(binary or self.binary, self.env, "msg", "-t", "bench", *args, stdin=stdin)

    def records(self):
        with self.trace.open("rb") as stream:
            stream.seek(self.offset)
            data = stream.readlines()
            self.offset = stream.tell()
        return [json.loads(line) for line in data]

    def shell_times(self, pane):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            path = self.root / "shell.tsv"
            rows = {}
            if path.exists():
                for line in path.read_text().splitlines():
                    parts = line.split()
                    if len(parts) == 3 and parts[0] == str(pane):
                        rows[parts[2]] = int(Decimal(parts[1]) * 1_000_000_000)
            if "ready" in rows and "entry" in rows:
                return rows
            time.sleep(0.002)
        raise RuntimeError(f"pane {pane} did not reach the shell startup marker")


@contextlib.contextmanager
def session(binary, traced):
    # Keep the Unix socket path below sockaddr_un.sun_path on Darwin.
    with tempfile.TemporaryDirectory(prefix="m04-", dir="/tmp") as path:
        bench = Session(binary, Path(path), traced)
        call(binary, bench.env, "new", "-s", "bench", "-d")
        try:
            bench.shell_times(1)
            yield bench
        finally:
            call(binary, bench.env, "kill-session", "-t", "bench")
            deadline = time.monotonic() + 5
            while list(bench.root.rglob("session-*.sock")):
                if time.monotonic() >= deadline:
                    raise RuntimeError("isolated session did not shut down")
                time.sleep(0.01)


def startup(bench, count, samples):
    for index in range(count):
        # Copying an executable to a fresh inode preserves its embedded signature. The disk
        # cache is deliberately untouched. Time only the first exec, then its immediate repeat.
        cold = bench.root / f"image-{index}"
        shutil.copy2(bench.binary, cold)
        try:
            for label in ("first-inode", "warm-inode"):
                bench.records()
                elapsed, epoch, pid, _ = bench.msg("layout", binary=cold)
                samples[f"{label}.wall"].append(elapsed)
                rows = bench.records()
                process, = [r for r in rows if r.get("event") == "process.timing" and r["pid"] == pid]
                samples[f"{label}.launch_to_entry"].append(process["entered_unix_us"] * 1000 - epoch)
                samples[f"{label}.clap"].append(process["parse_ns"])
                for phase in ["socket_connect", "peer_owner", "preface", "round_trip", "actor_queue", "handler"]:
                    matches = [r["elapsed_ns"] for r in rows if r.get("phase") == phase
                               and (r.get("method") == "layout" or (r.get("method") == "connect" and r["pid"] == pid))]
                    if len(matches) != 1:
                        raise RuntimeError(f"expected one {phase} sample, found {len(matches)}")
                    samples[f"{label}.{phase}"].extend(matches)
        finally:
            cold.unlink()


def pane_creation(bench, count, samples):
    # Rotate the six cases so that background load is shared across operations and shells.
    cases = [(kind, shell) for kind in ("split", "new_tab") for shell in ("minimal", "rc", "direct")]
    for rep in range(count):
        for kind, shell in cases[rep % len(cases):] + cases[:rep % len(cases)]:
            (bench.root / ".zshrc").write_text("".join(f"alias bench{i}=true\n" for i in range(500)) if shell == "rc" else "")
            if shell == "direct":
                place = "tab" if kind == "new_tab" else "split"
                args = ["run", bench.direct, "--placement", place, "--axis", "horizontal", "--pane-id", "1"]
            else:
                args = ["new-tab"] if kind == "new_tab" else ["split", "horizontal", "--pane-id", "1"]
            bench.records()
            wall, epoch, _, output = bench.msg(*args)
            result = json.loads(output)
            pane = result.get("new_pane_id", result["pane_id"])
            shell_times = bench.shell_times(pane)
            rows = bench.records()
            label = f"{kind}.{shell}"
            samples[label + ".wall"].append(wall)
            samples[label + ".launch_to_ready"].append(shell_times["ready"] - epoch)
            samples[label + ".shell_entry_to_ready"].append(shell_times["ready"] - shell_times["entry"])
            for phase in ("handler", "pty_spawn", "relayout"):
                spans = [r["elapsed_ns"] for r in rows if r.get("phase") == phase]
                if not spans:
                    raise RuntimeError(f"missing {phase} during {label}")
                samples[label + "." + phase].append(sum(spans))
            bench.msg("close-pane", "--pane-id", str(pane))


def batches(bench, count, samples):
    for rep in range(count):
        for workload in ("layout", "create_close"):
            for via in (("plan", "one_shot") if rep % 2 else ("one_shot", "plan")):
                methods = ["layout"] * 16 if workload == "layout" else ["split", "new_tab"] * 4
                steps = []
                for i, method in enumerate(methods):
                    step = {"id": f"a{i}", "method": method}
                    if method != "layout":
                        ref = f"pane{i}"
                        pointer = "/new_pane_id" if method == "split" else "/pane_id"
                        step.update(bind={ref: pointer})
                        if method == "split":
                            step.update(params={"axis": "Horizontal"}, pane_id=1)
                        steps.extend((step, {"id": f"c{i}", "method": "close_pane", "pane_id": {"$ref": ref}}))
                    else:
                        steps.append(step)
                if via == "plan":
                    # CLI plan validation and capability discovery are part of its measured cost.
                    data = json.dumps({"version": 1, "steps": steps}).encode()
                    wall, _, _, output = bench.msg("run-plan", stdin=data)
                    assert json.loads(output.splitlines()[-1])["status"] == "ok"
                else:
                    start = time.perf_counter_ns()
                    for method in methods:
                        args = {"layout": ["layout"], "split": ["split", "horizontal", "--pane-id", "1"],
                                "new_tab": ["new-tab"]}[method]
                        _, _, _, output = bench.msg(*args)
                        if method != "layout":
                            result = json.loads(output)
                            bench.msg("close-pane", "--pane-id", str(result.get("new_pane_id", result["pane_id"])))
                    wall = time.perf_counter_ns() - start
                samples[f"batch16.{workload}.{via}"].append(wall)


def snapshots(bench, count, samples):
    for _ in range(count):
        # Keep two saveable panes at capture time, and observe the real five-second debounce.
        _, _, _, result = bench.msg("new-tab")
        pane = json.loads(result)["pane_id"]
        phases = {}
        deadline = time.monotonic() + 8
        while "snapshot_write" not in phases and time.monotonic() < deadline:
            time.sleep(0.025)
            for row in bench.records():
                if row.get("phase") in ("snapshot_capture", "snapshot_write"):
                    phases[row["phase"]] = row["elapsed_ns"]
        for phase in ("snapshot_capture", "snapshot_write"):
            samples[phase].append(phases[phase])
        bench.msg("close-pane", "--pane-id", str(pane))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--samples", type=int, default=40)
    parser.add_argument("--batches", type=int, default=15)
    parser.add_argument("--snapshots", type=int, default=20)
    args = parser.parse_args()
    if min(args.samples, args.batches, args.snapshots) < 1:
        parser.error("all sample counts must be positive")
    binary = args.binary.resolve(strict=True)
    samples = defaultdict(list)
    with session(binary, True) as bench:
        startup(bench, args.samples, samples)
        pane_creation(bench, args.samples, samples)
    with session(binary, True) as bench:
        bench.records()
        snapshots(bench, args.snapshots, samples)
    with session(binary, False) as bench:
        batches(bench, args.batches, samples)
    summary = {}
    for name, values in sorted(samples.items()):
        ordered = sorted(values)
        summary[name] = {f"p{p}_ms": round(ordered[math.ceil(p / 100 * len(ordered)) - 1] / 1e6, 5)
                         for p in (50, 95, 99)}
    print(json.dumps({"platform": platform.platform(), "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                      "summary": summary, "samples_ns": samples}, indent=2))


if __name__ == "__main__":
    main()
