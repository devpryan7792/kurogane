"""
Unit and property-style generative tests for kurogane.yaml parser.
Verifies parsing of JSON, YAML, nested dictionaries, lists, booleans, and comments.
"""

import json
import os
import random
import string
import sys
import pytest

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "../../src")))

from kurogane.yaml import loads


def test_loads_json_fallback():
    data = {"app": "foot", "count": 42, "active": True}
    raw_json = json.dumps(data)
    parsed = loads(raw_json)
    assert parsed == data


def test_loads_simple_yaml_mapping():
    raw_yaml = """
appliance:
  name: test-app
  version: "1.0.0"
runtime:
  engine: arch
  packages:
    - foot
    - seatd
"""
    parsed = loads(raw_yaml)
    assert isinstance(parsed, dict)
    assert parsed["appliance"]["name"] == "test-app"
    assert parsed["appliance"]["version"] == "1.0.0"
    assert parsed["runtime"]["engine"] == "arch"
    assert parsed["runtime"]["packages"] == ["foot", "seatd"]


def test_loads_yaml_with_inline_comments():
    raw_yaml = """
hardware:
  memory: 1024M  # 1GB RAM quota
  cores: 4       # multi-core allocation
  audio: true    # enable ALSA dmix
"""
    parsed = loads(raw_yaml)
    assert parsed["hardware"]["memory"] == "1024M"
    assert parsed["hardware"]["cores"] == 4
    assert parsed["hardware"]["audio"] is True


def _emit_yaml_scalar(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    # Quote strings explicitly only when needed to exercise unquoted & quoted paths.
    return f'"{value}"' if any(c in value for c in (":", "#", " ")) else value


def _emit_yaml_mapping(data, indent=0):
    lines = []
    pad = "  " * indent
    for key, val in data.items():
        if isinstance(val, dict):
            lines.append(f"{pad}{key}:")
            lines.extend(_emit_yaml_mapping(val, indent + 1))
        elif isinstance(val, list):
            lines.append(f"{pad}{key}:")
            for item in val:
                lines.append(f"{pad}  - {_emit_yaml_scalar(item)}")
        else:
            lines.append(f"{pad}{key}: {_emit_yaml_scalar(val)}")
    return lines


def test_generative_yaml_roundtrip():
    """Generate real YAML documents (never JSON fallback) and verify exact roundtrip."""
    rng = random.Random(0xC0FFEE)
    for _ in range(50):
        data = {}
        num_sections = rng.randint(1, 3)
        for s in range(num_sections):
            section = {}
            for i in range(rng.randint(1, 4)):
                key = f"key_{i}"
                val_type = rng.choice(["int", "str", "bool", "list"])
                if val_type == "int":
                    section[key] = rng.randint(0, 100000)
                elif val_type == "str":
                    section[key] = "".join(rng.choices(string.ascii_lowercase, k=8))
                elif val_type == "bool":
                    section[key] = rng.choice([True, False])
                else:
                    section[key] = [rng.randint(0, 100) for _ in range(rng.randint(1, 4))]
            data[f"section_{s}"] = section

        yaml_text = "\n".join(_emit_yaml_mapping(data)) + "\n"
        assert not yaml_text.lstrip().startswith("{"), "Must emit YAML, not JSON"
        parsed = loads(yaml_text)
        assert parsed == data, f"YAML roundtrip mismatch:\n{yaml_text}\nExpected: {data}\nGot: {parsed}"
