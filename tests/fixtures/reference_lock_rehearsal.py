"""Rehearse locks for the shipped verification bundle against strictly local Git mirrors."""

from pathlib import Path
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib


def run(argv, env, expect=True):
    proc = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=20)
    if expect:
        if proc.returncode:
            raise RuntimeError(f"{argv[1:3]}: {proc.stderr}")
    elif proc.returncode == 0:
        raise RuntimeError("a missing Git revision was accepted")
    return proc.stdout


def main():
    mux = str(Path(sys.argv[1]).resolve(strict=True))
    examples = Path(__file__).resolve().parents[2] / "examples/plugins"
    bundle = "https://github.com/vivido-dev/vvmux-reference-verify"
    packages = {"agent": "typescript-agent", "chart": "vivid-chart", "dashboard": "python-dashboard"}
    with tempfile.TemporaryDirectory(prefix="vp-lock-", dir="/tmp") as directory:
        root = Path(directory)
        mirrors = root / "mirrors"
        env = dict(os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
                   GIT_ALLOW_PROTOCOL="file", GIT_TERMINAL_PROMPT="0", GIT_CONFIG_COUNT="1",
                   GIT_CONFIG_KEY_0=f"url.{mirrors.as_uri()}/.insteadOf",
                   GIT_CONFIG_VALUE_0="https://github.com/vivido-dev/vvmux-reference-",
                   GIT_AUTHOR_NAME="Fixture", GIT_COMMITTER_NAME="Fixture",
                   GIT_AUTHOR_EMAIL="fixture@example.invalid", GIT_COMMITTER_EMAIL="fixture@example.invalid",
                   GIT_AUTHOR_DATE="2026-01-01T00:00:00Z", GIT_COMMITTER_DATE="2026-01-01T00:00:00Z")
        def git(repo, *args):
            return run(["git", "-C", str(repo), *args], env).strip()
        def commit(repo, message):
            git(repo, "add", ".")
            git(repo, "commit", "-qm", message)
            return git(repo, "rev-parse", "HEAD")
        def installation(name):
            host = root / name
            host.mkdir(mode=0o700)
            (host / "runtime").mkdir(mode=0o700)
            return dict(env, HOME=str(host), XDG_CONFIG_HOME=str(host), XDG_DATA_HOME=str(host/"data"),
                        XDG_STATE_HOME=str(host/"state"), XDG_RUNTIME_DIR=str(host/"runtime"))

        old_env, clean_env = installation("prior"), installation("clean")
        revisions = {}
        for name, example in packages.items():
            repo = mirrors / name
            shutil.copytree(examples / example, repo, ignore=shutil.ignore_patterns("node_modules", "__pycache__"))
            git(repo, "init", "-q")
            (repo / "prior-fixture.txt").write_text("previous local artifact\n")
            commit(repo, "Previous reference")
        verification = mirrors / "verify"
        shutil.copytree(examples / "verification-bundle", verification)
        git(verification, "init", "-q")
        commit(verification, "Verification bundle local fixture")
        def lock(host):
            return (Path(host["HOME"]) / "vvmux/plugins/vvmux-plugin.lock").read_bytes()
        run([mux, "plugin", "install", bundle, "--yes"], old_env)
        before = lock(old_env)
        for name in packages:
            repo = mirrors / name
            (repo / "prior-fixture.txt").unlink()
            revisions[name] = commit(repo, "Reviewed reference")

        run([mux, "plugin", "install", bundle, "--yes"], clean_env)
        for name, revision in revisions.items():
            run([mux, "plugin", "update", f"dev.vivido.reference.{name}", "--ref", revision, "--yes"], old_env)
        clean = lock(clean_env)
        assert clean != before and clean == lock(old_env), "clean and upgraded locks diverged"
        for host in (old_env, clean_env):
            run([mux, "plugin", "resolve", "--frozen"], host)
        registry = Path(old_env["HOME"]) / "vvmux/plugins/registry.json"
        previous_registry = registry.read_bytes()
        run([mux, "plugin", "update", "dev.vivido.reference.chart", "--ref", "missing-fixture-revision", "--yes"], old_env, False)
        assert registry.read_bytes() == previous_registry and lock(old_env) == clean
        packages = tomllib.loads(clean.decode())["packages"]
        for name, revision in revisions.items():
            package, = [p for p in packages if p["id"] == "dev.vivido.reference." + name]
            assert package["commit"] == revision and package["artifact_digest"] and package["manifest_digest"]
        print(json.dumps({"fixture_git_commits": revisions, "locked_packages": len(packages),
                          "clean_equals_upgrade": True, "failed_update_preserved_registry_and_lock": True}))


if __name__ == "__main__":
    main()
