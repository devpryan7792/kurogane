"""
Unit tests for kurogane.composer layout math, type hints, boot-entry sanitization, and deduplication.
"""

import inspect
import typing

import pytest

from kurogane import composer
from kurogane.composer import (
    _dedupe_entry_name,
    _escape_qemu_opt_value,
    _sanitize_boot_field,
    compute_partition_layout,
)


def test_composer_type_hints_resolve_without_nameerror():
    """Catches missing typing imports (e.g. Dict/Any) masked by Python 3.14 PEP 649."""
    for _name, obj in inspect.getmembers(composer, inspect.isfunction):
        if obj.__module__ == composer.__name__:
            hints = typing.get_type_hints(obj)
            assert isinstance(hints, dict)


def test_single_slot_layout():
    cart_sizes = [("terminal", 10 * 1024 * 1024), ("editor", 15 * 1024 * 1024)]
    layout = compute_partition_layout(
        esp_size=128 * 1024 * 1024,
        data_size=256 * 1024 * 1024,
        cartridge_sizes=cart_sizes,
        ab_slots=False,
    )
    assert len(layout["cartridges"]) == 2
    assert layout["cartridges"][0]["label"] == "CART1"
    assert layout["cartridges"][1]["label"] == "CART2"
    for part in layout["cartridges"]:
        assert part["start"] % 2048 == 0
        assert part["size"] % 2048 == 0


def test_ab_dual_slot_layout():
    cart_sizes = [("terminal", 10 * 1024 * 1024)]
    layout = compute_partition_layout(
        esp_size=128 * 1024 * 1024,
        data_size=256 * 1024 * 1024,
        cartridge_sizes=cart_sizes,
        ab_slots=True,
    )
    assert len(layout["cartridges"]) == 2
    assert layout["cartridges"][0]["label"] == "CART1_A"
    assert layout["cartridges"][0]["slot"] == "A"
    assert layout["cartridges"][1]["label"] == "CART1_B"
    assert layout["cartridges"][1]["slot"] == "B"
    assert layout["cartridges"][0]["start"] + layout["cartridges"][0]["size"] == layout["cartridges"][1]["start"]


def test_partition_ceiling_math_never_truncates():
    one_mib = 1024 * 1024
    layout = compute_partition_layout(
        esp_size=one_mib + 1,
        data_size=one_mib + 511,
        cartridge_sizes=[("edge", one_mib + 1)],
    )
    assert layout["esp"]["size"] == 4096  # 2 MiB, never truncated to 1 MiB
    assert layout["cartridges"][0]["size"] == 4096
    assert layout["data"]["size"] == 4096


@pytest.mark.parametrize("bad_size", [0, -1, -4096, False])
def test_partition_layout_rejects_non_positive_sizes(bad_size):
    with pytest.raises(ValueError):
        compute_partition_layout(esp_size=1024 * 1024, data_size=1024 * 1024, cartridge_sizes=[("bad", bad_size)])
    with pytest.raises(ValueError):
        compute_partition_layout(esp_size=bad_size, data_size=1024 * 1024, cartridge_sizes=[("ok", 4096)])


def test_sanitize_boot_field_blocks_newline_injection():
    with pytest.raises(ValueError):
        _sanitize_boot_field("Legit Title\noptions init=/bin/sh", "appliance.description")
    with pytest.raises(ValueError):
        _sanitize_boot_field("bad\rtitle", "appliance.description")
    assert _sanitize_boot_field("  Clean Title  ", "appliance.description") == "Clean Title"


def test_dedupe_entry_name():
    seen: set[str] = set()
    assert _dedupe_entry_name("foot", seen) == "foot"
    assert _dedupe_entry_name("foot", seen) == "foot-2"
    assert _dedupe_entry_name("foot", seen) == "foot-3"
    assert _dedupe_entry_name("My App!", seen) == "my-app"


def test_escape_qemu_opt_value():
    assert _escape_qemu_opt_value("/tmp/a,b=c.img") == "/tmp/a,,b=c.img"
