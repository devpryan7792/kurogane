"""
Unit, differential, and adversarial tests for kurogane.yaml parser.
Tests both PyYAML (when available) and the pure-Python fallback explicitly.
"""

import json
import random
import string

import pytest

from kurogane.yaml import _fallback_loads, loads


def test_loads_json_fallback():
    data = {"app": "foot", "count": 42, "active": True}
    assert loads(json.dumps(data)) == data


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
    parsed = _fallback_loads(raw_yaml)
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
    parsed = _fallback_loads(raw_yaml)
    assert parsed["hardware"]["memory"] == "1024M"
    assert parsed["hardware"]["cores"] == 4
    assert parsed["hardware"]["audio"] is True


_DIFFERENTIAL_VALID_PROBES = [
    "",
    "   # comment only\n",
    "- https://youtube.com",
    "- https://example.com/#frag",
    '"hello \\" # str"',
    "key: 'it''s # fine'",
    "a: |\n  # keep\n  line2",
    "a: >\n  # keep\n  line2",
    "a: |-\n  # strip\n  line2\n",
    "a: [x, \"y, z\", w]",
    "a: {k: 1, m: \"v, 2\"}",
    "mode: 0755",
    "mode: 0o755",
    "flags:\n  - yes\n  - no\n  - on\n  - off\n  - null\n  - ~",
    "items:\n  - name: first\n    url: https://example.com/#one\n  - name: second\n    count: 2",
    "empty_list: []\nempty_map: {}",
    "list_same_indent:\n- alpha\n- beta",
    "nested:\n  a:\n    b:\n      c: 123",
    "num_float: 3.14\nnum_neg: -42\nnum_hex: 0x1f",
    "desc: unquoted value#not-a-comment",
]

_DIFFERENTIAL_INVALID_PROBES = [
    '"foo" + "bar"',
    "a: 1\n    b: 2",
    "\ta: 1",
    "just garbage without colon\nand more garbage",
    "a: [1, 2",
    "a: {k: 1",
    'unterminated: "abc',
    "anchor: &x 1\nalias: *x",
]


@pytest.mark.parametrize("doc", _DIFFERENTIAL_VALID_PROBES)
def test_fallback_matches_pyyaml_valid_probes(doc):
    pyyaml = pytest.importorskip("yaml")
    assert _fallback_loads(doc) == pyyaml.safe_load(doc), f"Mismatch on {doc!r}"


@pytest.mark.parametrize("doc", _DIFFERENTIAL_INVALID_PROBES)
def test_fallback_rejects_invalid_and_unsupported_probes(doc):
    with pytest.raises(ValueError):
        _fallback_loads(doc)


def test_fallback_recursion_depth_limit():
    deep = "[" * 1500 + "]" * 1500
    with pytest.raises(ValueError, match="depth"):
        _fallback_loads(deep)


def _emit_yaml_scalar(value):
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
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
    rng = random.Random(0xC0FFEE)
    for _ in range(50):
        data = {}
        for s in range(rng.randint(1, 3)):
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
        assert loads(yaml_text) == data
        assert _fallback_loads(yaml_text) == data
