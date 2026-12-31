"""
Unit tests for kurogane.cli dispatching, subprocess execution, and SIGPIPE safety.
"""

import subprocess
import sys
from pathlib import Path

import pytest

from kurogane.cli import main

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
CLI_BIN = REPO_ROOT / "kurogane"


def test_cli_help_exits_zero(capsys):
    with pytest.raises(SystemExit) as excinfo:
        main(["--help"])
    assert excinfo.value.code == 0
    captured = capsys.readouterr()
    assert "usage:" in captured.out.lower()
    assert "kurogane" in captured.out.lower()


def test_cli_validate_success(capsys):
    recipe = str(REPO_ROOT / "recipes" / "terminal-foot.yaml")
    ret = main(["validate", recipe])
    assert ret == 0
    captured = capsys.readouterr()
    assert "[PASS]" in captured.out


def test_cli_validate_failure(capsys):
    recipe = str(REPO_ROOT / "recipes" / "non_existent_recipe.yaml")
    ret = main(["validate", recipe])
    assert ret == 1
    captured = capsys.readouterr()
    assert "[FAIL]" in captured.err


def test_cli_subprocess_all_recipes():
    recipes = (
        sorted((REPO_ROOT / "recipes").glob("*.yaml"))
        + sorted((REPO_ROOT / "recipes" / "experimental").glob("*.yaml"))
        + sorted((REPO_ROOT / "recipes" / "community").glob("*.yaml"))
    )
    assert len(recipes) >= 10
    res = subprocess.run(
        [str(CLI_BIN), "validate", *[str(r) for r in recipes]],
        capture_output=True,
        text=True,
    )
    assert res.returncode == 0, res.stderr
    assert res.stdout.count("[PASS]") == len(recipes)


def test_cli_sigpipe_help_exits_cleanly():
    proc = subprocess.Popen(
        [str(CLI_BIN), "--help"],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.stdout is not None
    proc.stdout.close()
    _, stderr = proc.communicate(timeout=10)
    assert proc.returncode == 0, f"Unexpected exit {proc.returncode}, stderr={stderr!r}"
    assert stderr == b"", f"Expected empty stderr on SIGPIPE, got {stderr!r}"


def test_cli_compose_ab_slots_flag_dispatched(monkeypatch, tmp_path):
    captured = {}

    def fake_compose(output_img, targets, ab_slots=False):
        captured["output"] = output_img
        captured["targets"] = targets
        captured["ab_slots"] = ab_slots
        return output_img

    import kurogane.composer as composer_mod

    monkeypatch.setattr(composer_mod, "compose_disk", fake_compose)
    rc = main(["compose", "-o", str(tmp_path / "disk.img"), "--ab-slots", "a.img", "b.img"])
    assert rc == 0
    assert captured["ab_slots"] is True
    assert captured["targets"] == ["a.img", "b.img"]


def test_cli_test_golden_and_stress_catch_errors(monkeypatch, capsys):
    import kurogane.runner as runner_mod

    def boom(**_kwargs):
        raise RuntimeError("simulated runner failure")

    monkeypatch.setattr(runner_mod, "run_appliance", boom)
    assert main(["test-golden", "missing.img"]) == 1
    assert "simulated runner failure" in capsys.readouterr().err
    assert main(["stress", "missing.img", "--duration", "5"]) == 1
    assert "simulated runner failure" in capsys.readouterr().err
    assert main(["stress", "missing.img", "--duration", "0"]) == 1


def test_cli_proxy_compositor_accepted_by_parser(monkeypatch):
    import kurogane.runner as runner_mod

    seen = {}

    def fake_run(**kwargs):
        seen.update(kwargs)
        return 0

    monkeypatch.setattr(runner_mod, "run_appliance", fake_run)
    rc = main(["run", "recipes/terminal-foot.yaml", "--compositor", "proxy"])
    assert rc == 0
    assert seen["compositor"] == "proxy"
    assert sys.version_info >= (3, 10)
