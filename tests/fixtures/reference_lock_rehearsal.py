"""Rehearse locks for the shipped verification bundle against strictly local Git mirrors."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path


def run(argv, env, expect=True):
    proc = subprocess.run(argv, env=env, capture_output=True, text=True, timeout=20, check=False)
    if expect:
        if proc.returncode:
            raise RuntimeError(f"{argv[1:3]}: {proc.stderr}")
    elif proc.returncode == 0:
        raise RuntimeError(f"{argv[1:3]} unexpectedly succeeded")
    else:
        return proc.stderr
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
        def installation(name, autocrlf, eol):
            host = root / name
            host.mkdir(mode=0o700)
            (host / "runtime").mkdir(mode=0o700)
            profile = dict(
                env,
                HOME=str(host),
                GIT_CONFIG_GLOBAL=str(host / ".gitconfig"),
                XDG_CONFIG_HOME=str(host),
                XDG_DATA_HOME=str(host / "data"),
                XDG_STATE_HOME=str(host / "state"),
                XDG_RUNTIME_DIR=str(host / "runtime"),
            )
            run(["git", "-C", str(host), "config", "--global", "core.autocrlf", autocrlf], profile)
            run(["git", "-C", str(host), "config", "--global", "core.eol", eol], profile)
            return profile

        old_env = installation("prior", "true", "crlf")
        clean_env = installation("clean", "false", "lf")
        eol_env = installation("eol", "false", "crlf")
        attributes = root / "user-attributes"
        attributes.write_bytes(b"*.toml text eol=crlf\n")
        attrs_env = installation("attrs", "false", "lf")
        run(["git", "-C", str(root), "config", "--global", "core.attributesFile", str(attributes)], attrs_env)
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
        bundle_revision = commit(verification, "Verification bundle local fixture")
        def lock(host):
            return (Path(host["HOME"]) / "vvmux/plugins/vvmux-plugin.lock").read_bytes()
        run([mux, "plugin", "install", bundle, "--yes"], old_env)
        before = lock(old_env)
        for name in packages:
            repo = mirrors / name
            (repo / "prior-fixture.txt").unlink()
            if name == "chart":
                (repo / ".gitattributes").write_bytes(b"rows.txt text\nlaunch.cmd text eol=crlf\nprobe.bin -text\n")
                (repo / "rows.txt").write_bytes(b"first\nsecond\n")
                (repo / "launch.cmd").write_bytes(b"@echo off\n")
                (repo / "probe.bin").write_bytes(b"\0\r\n\xff\n")
            revisions[name] = commit(repo, "Reviewed reference")

        run([mux, "plugin", "install", bundle, "--yes"], clean_env)
        run([mux, "plugin", "install", bundle, "--yes"], eol_env)
        run([mux, "plugin", "install", bundle, "--yes"], attrs_env)
        for name in packages:
            repo = mirrors / name
            (repo / "later.txt").write_bytes(b"unreviewed branch tip\n")
            tip = commit(repo, "Later branch tip")
            assert tip != revisions[name]
        for name, revision in revisions.items():
            run([mux, "plugin", "update", f"dev.vivido.reference.{name}", "--ref", revision, "--yes"], old_env)
        clean = lock(clean_env)
        assert clean != before and clean == lock(old_env), "clean and upgraded locks diverged"
        assert clean == lock(eol_env), "core.eol changed the frozen lock"
        assert clean == lock(attrs_env), "global attributes changed the frozen lock"
        for host in (old_env, clean_env, eol_env, attrs_env):
            run([mux, "plugin", "resolve", "--frozen"], host)
            state = json.loads((Path(host["HOME"]) / "vvmux/plugins/registry.json").read_bytes())
            chart = Path(state["plugins"]["dev.vivido.reference.chart"]["root"])
            assert (chart / "rows.txt").read_bytes() == b"first\nsecond\n"
            assert (chart / "launch.cmd").read_bytes() == b"@echo off\r\n"
            assert (chart / "probe.bin").read_bytes() == b"\0\r\n\xff\n"
            # Frozen verification still covers the exact installed bytes.
            rows = chart / "rows.txt"
            rows.write_bytes(b"first\r\nsecond\r\n")
            refused = run([mux, "plugin", "resolve", "--frozen"], host, False)
            assert "--frozen lock does not match the registry" in refused
            assert lock(host) == clean
            rows.write_bytes(b"first\nsecond\n")
            run([mux, "plugin", "resolve", "--frozen"], host)
        registry = Path(old_env["HOME"]) / "vvmux/plugins/registry.json"
        previous_registry = registry.read_bytes()
        run([mux, "plugin", "update", "dev.vivido.reference.chart", "--ref", "missing-fixture-revision", "--yes"], old_env, False)
        assert registry.read_bytes() == previous_registry and lock(old_env) == clean
        packages = tomllib.loads(clean.decode())["packages"]
        revisions["verify"] = bundle_revision
        assert len(packages) == len(revisions)
        for name, revision in revisions.items():
            package, = [p for p in packages if p["id"] == "dev.vivido.reference." + name]
            assert package["source"] == "https://github.com/vivido-dev/vvmux-reference-" + name
            assert package["commit"] == revision and package["artifact_digest"] and package["manifest_digest"]

        # Recreate the lock from an empty registry after every dependency's
        # default branch has advanced. Install the frozen dependencies first.
        pinned_env = installation("pinned", "false", "lf")
        ordered = sorted(packages, key=lambda package: package["source"] == bundle)
        for package in ordered:
            run([mux, "plugin", "install", package["source"], "--ref", package["commit"], "--yes"], pinned_env)
        assert lock(pinned_env) == clean, "pin replay did not recreate the reviewed lock"
        run([mux, "plugin", "resolve", "--frozen"], pinned_env)

        moving_env = installation("moving", "false", "lf")
        run([mux, "plugin", "install", bundle, "--ref", bundle_revision, "--yes"], moving_env)
        assert lock(moving_env) != clean, "pinning the bundle alone should follow moved dependencies"

        print(json.dumps({"fixture_git_commits": revisions, "locked_packages": len(packages),
                          "lock_sha256": hashlib.sha256(clean).hexdigest(),
                          "lock_packages": packages,
                          "checkout_settings": ["true/crlf", "false/lf", "false/crlf"],
                          "global_attributes_isolated": True,
                          "upgraded_to_reviewed_non_tip_commits": True,
                          "fresh_install_from_frozen_refs": True,
                          "bundle_pin_alone_followed_moved_dependencies": True,
                          "explicit_crlf_and_binary_preserved": True,
                          "frozen_refused_edited_line_endings": True,
                          "clean_equals_upgrade": True, "failed_update_preserved_registry_and_lock": True}))


if __name__ == "__main__":
    main()
