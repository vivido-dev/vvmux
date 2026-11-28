"""Bounded load driver for the opt-in multi_client::plugin_preview_soak test."""

from collections import Counter, defaultdict
import json
import math
import os
from pathlib import Path
import selectors
import shlex
import subprocess
import sys
import time

MAX_SOAK_SECONDS = 240
MAX_RETAINED_JOBS = 200


def worker(mode):
    if mode in ("blocked", "crashed", "oversized"):
        with (Path(os.environ["HOME"]) / (mode + ".ran")).open("a") as sink:
            sink.write(str(os.getpid()) + "\n")
    if mode == "blocked":
        time.sleep(8)
    elif mode == "oversized":
        sys.stdout.buffer.write(b"x" * (1024 * 1024 + 100))
    elif mode == "crashed":
        sys.exit(17)
    elif mode == "flood":
        # Keep the PTY producing for the entire measurement, including startup.
        for _ in range(20 * (MAX_SOAK_SECONDS + 30)):
            print("x" * 4095, flush=True)
            time.sleep(0.05)
    else:
        raise ValueError(mode)


def main():
    binary, directory, config, session, producer = sys.argv[1:]
    root = Path(directory)
    duration = int(os.environ.get("VVMUX_PREVIEW_SOAK_SECONDS", "60"))
    if not 2 <= duration <= MAX_SOAK_SECONDS:
        raise ValueError(f"soak duration must be between 2 and {MAX_SOAK_SECONDS} seconds")
    env = dict(os.environ, HOME=directory, XDG_RUNTIME_DIR=directory, XDG_CONFIG_HOME=directory,
               XDG_STATE_HOME=str(root / "state"))
    env.pop("VVMUX_SESSION", None)
    env.pop("VVMUX_PANE_ID", None)
    def cli(*args, stdin=None):
        output = subprocess.run([binary, *args], env=env, input=stdin, capture_output=True, timeout=5)
        if output.returncode:
            raise RuntimeError(f"{args[0:2]}: {output.stderr.decode()}")
        return json.loads(output.stdout) if output.stdout.strip() else None

    def msg(*args):
        return cli("msg", "--target", session, *args)

    package = root / "pressure-plugin"
    package.mkdir(mode=0o700)
    driver = Path(__file__).resolve()
    (package / "worker.py").write_bytes(driver.read_bytes())
    (package / "schema.json").write_text('{"type":"object"}')
    manifest = ['manifest_version=1', '[plugin]', 'id="dev.preview.pressure"', 'name="Preview fixture"',
                'version="1.0.0"', 'min_vvmux_version="0.4.0"', 'description="Preview qualification"', 'platforms=["macos","linux"]', 'permissions=[]']
    modes = ["blocked", "oversized", "crashed"]
    for mode in modes:
        manifest.extend(['[[actions]]', f'id="{mode}"', f'title="{mode}"', 'description="Disposable qualification job"',
                         'input_schema="schema.json"', 'output_schema="schema.json"', 'timeout_ms=700',
                         'command=' + json.dumps([sys.executable, "worker.py", mode])])
    (package / "vvmux-plugin.toml").write_text("\n".join(manifest))
    link = subprocess.run([binary, "plugin", "link", str(package), "--yes"], env=env, capture_output=True)
    assert link.returncode == 0, link.stderr.decode()
    server, = [s for s in cli("list", "--json")["sessions"] if s["name"] == session]
    def rss():
        return int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(server["pid"])]))

    cmd = f"exec {shlex.quote(sys.executable)} {shlex.quote(str(driver))} flood"
    flood = str(msg("run", cmd, "--pane-id", "1", "--no-focus")["pane_id"])
    sub = subprocess.Popen([binary, "msg", "-t", session, "subscribe", "--after", "0",
                            "--name", "pane.output", "--pane-id", flood],
                           env=env, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    samples = defaultdict(list)
    jobs = []
    submitted = []
    statuses = Counter()

    def collect_job(job_id, mode):
        deadline = time.monotonic() + 5
        while True:
            job = cli("plugin", "job", "status", job_id)
            status = job["status"]
            if status not in ("queued", "running"):
                break
            if time.monotonic() >= deadline:
                raise RuntimeError(f"{mode} job failed to terminate")
            time.sleep(0.02)
        statuses[(mode, status)] += 1
        if mode == "blocked" and status != "timed_out":
            logs = cli("plugin", "job", "logs", job_id)
            assert status == "failed" and logs.get("stderr", "").startswith("busy:"), (mode, status)
            statuses[(mode, status)] -= 1
            statuses[(mode, "busy")] += 1
        assert status in ("failed", "timed_out"), (mode, status)

    try:
        with selectors.DefaultSelector() as poll:
            poll.register(sub.stdout, selectors.EVENT_READ)
            assert poll.select(3), "subscriber never received its first event"
        assert json.loads(sub.stdout.readline())["name"] == "pane.output"
        # Keep the pipe open and unread after the handshake.
        def delivered():
            viewer, = [c for c in msg("list-clients")["clients"] if c["presenter"]]
            return viewer["retained_media_acknowledgements"]

        def timed(key, func):
            start = time.monotonic()
            result = func()
            elapsed = time.monotonic() - start
            assert elapsed < 2, f"{key} exceeded two seconds: {elapsed}"
            samples[key].append(elapsed * 1000)
            return result

        memory = [rss()]
        initial = delivered()
        iteration = 0
        start = time.monotonic()
        rss_windows = defaultdict(list)
        while time.monotonic() - start < duration:
            for mode in modes:
                job = cli("plugin", "invoke", "dev.preview.pressure/" + mode, "--target", session, "--detach")
                jobs.append((job["job_id"], mode))
                submitted.append(job["job_id"])
            before = msg("session-inspect")["session_sequence"]
            iteration += 1
            marker = "PREVIEW-" + str(iteration)
            def pty():
                msg("submit", "printf 'PREVIEW-%s\\n' " + str(iteration), "--pane-id", "1")
                msg("wait", "output", marker, "--pane-id", "1", "--timeout", "2s")
            timed("pty_echo_ms", pty)
            timed("render_ack_ms", lambda: msg("wait", "rendered", "--after-session", str(before), "--timeout", "2s"))
            timed("reload_ms", lambda: msg("reload-config"))
            previous = delivered()
            def raster():
                (root / "frame.tmp").write_text(str(10 + iteration))
                (root / "frame.tmp").replace(root / "next-frame")
                deadline = time.monotonic() + 2
                while delivered() <= previous:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("new raster delivery was not acknowledged")
            timed("raster_trigger_to_ack_ms", raster)
            while len(jobs) > 9:
                collect_job(*jobs.pop(0))
            memory.append(rss())
            rss_windows[int((time.monotonic() - start) // 30) * 30].append(memory[-1])
            time.sleep(0.3)
        final = delivered()
        assert final - initial >= iteration
        for job_id, mode in jobs:
            collect_job(job_id, mode)

        # Completion order can differ from submission order. Query each job through
        # the public CLI after every job settles and before submitting the kill-switch job.
        retained = 0
        for job_id in submitted:
            result = subprocess.run([binary, "plugin", "job", "status", job_id], env=env,
                                    capture_output=True, timeout=5)
            if result.returncode == 0:
                assert json.loads(result.stdout)["status"] in ("timed_out", "failed")
                retained += 1
            else:
                assert b"job_not_found" in result.stderr, result.stderr.decode()
        assert retained == min(len(submitted), MAX_RETAINED_JOBS), (retained, len(submitted))

        for mode in modes:
            assert (root / (mode + ".ran")).is_file(), f"{mode} never reached its worker"
        assert statuses[("blocked", "timed_out")] > 0, "no blocked worker reached its deadline"

        # Prove the switch revokes a live job and leaves unrelated PTY/control usable.
        started_file = root / "blocked.ran"
        previous_pids = started_file.read_text().splitlines()
        cli("plugin", "invoke", "dev.preview.pressure/blocked", "--target", session, "--detach")
        deadline = time.monotonic() + 2
        while len(started_file.read_text().splitlines()) == len(previous_pids):
            if time.monotonic() >= deadline:
                raise RuntimeError("kill-switch worker never started")
            time.sleep(0.01)
        active_pid = int(started_file.read_text().splitlines()[-1])
        c = Path(config)
        c.write_text(c.read_text().replace("enabled=true", "enabled=false"))
        msg("reload-config")
        catalog = subprocess.run([binary, "plugin", "catalog", "--target", session, "--json"], env=env, capture_output=True, timeout=5)
        assert catalog.returncode and b"plugin_disabled" in catalog.stderr, "kill switch did not refuse discovery"
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            try:
                os.kill(active_pid, 0)
            except ProcessLookupError:
                break
            time.sleep(0.02)
        else:
            raise RuntimeError("kill-switch worker still exists")
        msg("close-pane", "--pane-id", flood)
        iteration += 1
        marker = "PREVIEW-" + str(iteration)
        timed("post_disable_pty_ms", pty)
        time.sleep(1)
        after = rss()
        print(json.dumps({"duration_seconds": duration, "checkpoints": len(samples["pty_echo_ms"]), "delivered": final - initial,
                         "jobs": {"/".join(k): v for k, v in statuses.items() if v},
                         "job_retention": {"submitted": len(submitted), "retained": retained,
                                           "evicted": len(submitted) - retained},
                         "worker_starts": {mode: len((root / (mode + ".ran")).read_text().splitlines()) for mode in modes},
                         "rss_kib": {"before": memory[0], "peak": max(memory), "after_disable": after},
                         "rss_30s_windows": [{"start_s": start_s, "samples": len(values),
                                              "min_kib": min(values), "max_kib": max(values)}
                                             for start_s, values in sorted(rss_windows.items())],
                         "latency_ms": {k: {"p50": round(sorted(v)[math.ceil(len(v)*.5)-1], 3),
                                             "p95": round(sorted(v)[math.ceil(len(v)*.95)-1], 3),
                                             "max": round(max(v), 3)} for k, v in samples.items()}}, sort_keys=True))
    finally:
        sub.kill()
        sub.wait(timeout=3)


if __name__ == "__main__":
    if len(sys.argv) == 2:
        worker(sys.argv[1])
    else:
        main()
