import os
import sys
import pytest

sys.path.insert(0, os.path.abspath(os.path.join(os.path.dirname(__file__), "../../src")))

from kurogane.composer import compute_partition_layout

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
    # 1 MiB alignment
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
    # Consecutive non-overlapping sectors
    assert layout["cartridges"][0]["start"] + layout["cartridges"][0]["size"] == layout["cartridges"][1]["start"]
