"""
Unit tests for kurogane.schema cross-checked directly against spec/kurogane.schema.json.
"""

import copy
import glob
from pathlib import Path

import pytest

from kurogane.schema import ValidationError, load_schema, validate_manifest, validate_with_jsonschema
from kurogane.yaml import load as yaml_load

REPO_ROOT = Path(__file__).resolve().parent.parent.parent


def _base_manifest():
    return {
        "appliance": {"name": "test-app", "version": "1.0.0"},
        "runtime": {"engine": "arch"},
        "display": {"entrypoint": "/bin/true"},
        "storage": {"mode": "persistent"},
        "hardware": {},
    }


def test_all_recipes_validate_with_both_validators():
    recipe_files = sorted(
        glob.glob(str(REPO_ROOT / "recipes" / "*.yaml"))
        + glob.glob(str(REPO_ROOT / "recipes" / "experimental" / "*.yaml"))
        + glob.glob(str(REPO_ROOT / "recipes" / "community" / "*.yaml"))
    )
    assert len(recipe_files) >= 10
    for recipe_path in recipe_files:
        data = yaml_load(recipe_path)
        snapshot = copy.deepcopy(data)
        validated = validate_manifest(data, strict_jsonschema=True)
        assert data == snapshot, f"validate_manifest mutated caller dict for {recipe_path}"
        assert isinstance(validated, dict)


def test_schema_file_loads_and_allows_proxy():
    schema_def = load_schema()
    comp_enum = schema_def["properties"]["display"]["properties"]["compositor"]["enum"]
    assert "proxy" in comp_enum
    manifest = _base_manifest()
    manifest["display"]["compositor"] = "proxy"
    validated = validate_manifest(manifest, strict_jsonschema=True)
    assert validated["display"]["compositor"] == "proxy"
    assert validated["display"]["proxy_backend"] == "cage"


def test_validate_manifest_does_not_mutate_input():
    manifest = _base_manifest()
    before = copy.deepcopy(manifest)
    validated = validate_manifest(manifest)
    assert manifest == before
    assert validated["runtime"]["packages"] == []
    assert validated["display"]["compositor"] == "cage"
    assert validated["hardware"]["memory"] == "1024M"
    assert validated["hardware"]["cores"] == 2


def test_reject_non_dict_root():
    with pytest.raises(ValidationError, match="Manifest root must be a mapping/dictionary"):
        validate_manifest(["not", "a", "dict"])


def test_reject_missing_required_section():
    with pytest.raises(ValidationError, match="Missing required top-level section"):
        validate_manifest({"appliance": {"name": "app", "version": "1.0"}})


def test_reject_unknown_top_level_section():
    manifest = _base_manifest()
    manifest["unknown_section"] = {}
    with pytest.raises(ValidationError, match="Unknown top-level property"):
        validate_manifest(manifest)
    with pytest.raises(ValidationError, match="Additional properties"):
        validate_with_jsonschema(manifest)


@pytest.mark.parametrize("invalid_name", ["", "   ", "App_With_Capital", "invalid@character", "spaces in name", "app.with.dots"])
def test_reject_invalid_appliance_name(invalid_name):
    manifest = _base_manifest()
    manifest["appliance"]["name"] = invalid_name
    with pytest.raises(ValidationError):
        validate_manifest(manifest)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(manifest)


@pytest.mark.parametrize("invalid_engine", ["ubuntu", "debian", "fedora", "nixos", 123])
def test_reject_invalid_engine(invalid_engine):
    manifest = _base_manifest()
    manifest["runtime"]["engine"] = invalid_engine
    with pytest.raises(ValidationError):
        validate_manifest(manifest)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(manifest)


@pytest.mark.parametrize("invalid_compositor", ["gnome", "kde", "xorg", "wayfire"])
def test_reject_invalid_compositor(invalid_compositor):
    manifest = _base_manifest()
    manifest["display"]["compositor"] = invalid_compositor
    with pytest.raises(ValidationError, match="Invalid display.compositor"):
        validate_manifest(manifest)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(manifest)


@pytest.mark.parametrize("invalid_quota", ["256X", "-10M", "abc", "100GB_extra", "!!M", "0", "0M", 0, None])
def test_reject_invalid_quota(invalid_quota):
    manifest = _base_manifest()
    manifest["storage"]["quota"] = invalid_quota
    with pytest.raises(ValidationError, match="storage.quota"):
        validate_manifest(manifest)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(manifest)


def test_schema_drift_fixes_match_jsonschema():
    # bool rejected for cores
    m = _base_manifest()
    m["hardware"]["cores"] = True
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    # int rejected for memory
    m = _base_manifest()
    m["hardware"]["memory"] = 1024
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    # non-string description / author / env value rejected
    for field in ("description", "author"):
        m = _base_manifest()
        m["appliance"][field] = 42
        with pytest.raises(ValidationError):
            validate_manifest(m)
        with pytest.raises(ValidationError):
            validate_with_jsonschema(m)

    m = _base_manifest()
    m["runtime"]["environment"] = {"GOOD": 123}
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    # newline / bad env key rejected
    m = _base_manifest()
    m["runtime"]["environment"] = {"BAD=KEY": "ok"}
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    m = _base_manifest()
    m["runtime"]["environment"] = {"FOO": "bar\nINJECT=1"}
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    # non-absolute mount_point rejected
    m = _base_manifest()
    m["storage"]["mount_point"] = "relative/path"
    with pytest.raises(ValidationError):
        validate_manifest(m)
    with pytest.raises(ValidationError):
        validate_with_jsonschema(m)

    # cage + session entrypoint rejected
    m = _base_manifest()
    m["display"]["compositor"] = "cage"
    m["display"]["entrypoint"] = "/usr/bin/workstation-session"
    with pytest.raises(ValidationError, match="single-application"):
        validate_manifest(m)


def test_schema_rejects_trailing_newlines_and_missing_jsonschema():
    import builtins
    from unittest.mock import patch

    m = _base_manifest()
    m["appliance"]["name"] = "evil\n"
    with pytest.raises(ValidationError):
        validate_manifest(m)

    m = _base_manifest()
    m["hardware"]["memory"] = "512M\n"
    with pytest.raises(ValidationError):
        validate_manifest(m)

    m = _base_manifest()
    m["storage"]["quota"] = "64M\n"
    with pytest.raises(ValidationError):
        validate_manifest(m)

    real_import = builtins.__import__

    def fake_import(name, *args, **kwargs):
        if name == "jsonschema":
            raise ImportError("mocked missing jsonschema")
        return real_import(name, *args, **kwargs)

    with patch("builtins.__import__", side_effect=fake_import):
        with pytest.raises(ValidationError, match="jsonschema"):
            validate_with_jsonschema(_base_manifest())
