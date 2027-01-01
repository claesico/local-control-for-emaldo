"""Cross-language golden-vector parity for lce's vendor_cloud payloads.

Run from the repository root with stdlib Python only:
    python3 -m unittest tests/test_protocol_parity.py

The 0x06 hex vectors live in tests/fixtures/battery_0x06_vectors.json and are
asserted byte-for-byte against Rust `battery_info_payload` output by the Rust
unit test `battery_0x06_golden_vectors_match_shared_fixture`. This module feeds
the exact same wire bytes to `emaldo_re.e2e` and checks fields, switch booleans,
0.01 Ah -> Wh conversion and phantom/fan guards.
"""

from __future__ import annotations

import json
import re
import struct
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from emaldo_re import e2e  # noqa: E402

FIXTURE_PATH = ROOT / "tests" / "fixtures" / "battery_0x06_vectors.json"


def _lp(data: bytes) -> bytes:
    return bytes([len(data)]) + data


def _app_pkg_version() -> str:
    text = (ROOT / "app" / "Cargo.toml").read_text(encoding="utf-8")
    m = re.search(r'(?m)^\[package\][\s\S]*?^version\s*=\s*"([^"]+)"', text)
    assert m is not None, "package version not found in app/Cargo.toml"
    return m.group(1)


def _battery_wire_bytes(v: dict, version: str) -> bytes:
    exp = v["expected"]
    header = bytes.fromhex(v["header_hex"])
    tail = bytes.fromhex(v["tail_hex"])
    payload = (
        header
        + _lp(exp["id_info"].encode("ascii"))
        + _lp(version.encode("ascii"))
        + _lp(exp["barcode"].encode("ascii"))
        + tail
    )
    # Independently walk the 3 length-prefixed strings to the tail.
    pos = 24
    for _ in range(3):
        n = payload[pos]
        pos += 1 + n
    assert pos == len(payload) - 5, "unexpected string length prefixes"
    assert payload[pos:] == tail
    return payload


def _cabinet_state_wire(water: int, version: bytes, idx: int) -> bytes:
    return bytes([water, 0, 0, 0, len(version)]) + version + bytes([idx])


class ProtocolParityTest(unittest.TestCase):
    def test_battery_0x06_golden_vectors(self) -> None:
        fixture = json.loads(FIXTURE_PATH.read_text(encoding="utf-8"))
        vectors = fixture["vectors"]
        self.assertGreaterEqual(len(vectors), 3)
        version = f"lce {_app_pkg_version()}"
        seen_flags: set[int] = set()

        for v in vectors:
            with self.subTest(vector=v["name"]):
                exp = v["expected"]
                payload = _battery_wire_bytes(v, version)
                # Non-empty strings and explicit bytes AFTER barcode.
                self.assertTrue(exp["id_info"])
                self.assertTrue(exp["barcode"])
                tail = bytes.fromhex(v["tail_hex"])
                want_tail = bytes([
                    exp["cabinet_index"],
                    exp["position_index"],
                    exp["index"],
                ]) + struct.pack("<H", exp["capacity_wh"])
                self.assertEqual(tail, want_tail, "tail field order/values")
                self.assertEqual(payload[-5:], want_tail)

                # Probe decrypt filter accepts open-MOS switch-flag headers.
                self.assertIn((exp["switch_flags"], 0x00), e2e.BATTERY_HEADERS)
                self.assertIn(e2e.HEADER_BATTERY, e2e.BATTERY_HEADERS)

                d = e2e.parse_battery_data(payload)
                self.assertIsNotNone(d, "open-MOS / switch-flag vector must not be dropped")
                assert d is not None

                flags = exp["switch_flags"]
                self.assertEqual(d["state_flags"], flags)
                self.assertEqual(d["discharge_switch_on"], exp["discharge_switch_on"])
                self.assertEqual(d["charge_switch_on"], exp["charge_switch_on"])
                self.assertEqual(d["discharge_on"], exp["discharge_switch_on"])
                self.assertEqual(d["charge_on"], exp["charge_switch_on"])
                self.assertEqual(d["discharge_switch_on"], bool(flags & 1))
                self.assertEqual(d["charge_switch_on"], bool(flags & 2))
                if flags in (1, 2):
                    # Exactly one MOS open: never report both switch booleans true.
                    self.assertNotEqual(d["discharge_switch_on"], d["charge_switch_on"])

                # Wh = raw * voltage_mv / 100_000 (0.01 Ah, not 0.5 Wh ticks).
                mv = exp["voltage_mv"]
                self.assertEqual(
                    d["current_energy_wh"],
                    (exp["cur_charge_raw"] * mv + 50_000) // 100_000,
                )
                self.assertEqual(
                    d["full_energy_wh"],
                    (exp["full_charge_raw"] * mv + 50_000) // 100_000,
                )
                self.assertEqual(d["current_energy_wh"], exp["current_energy_wh"])
                self.assertEqual(d["full_energy_wh"], exp["full_energy_wh"])

                self.assertEqual(d["soc"], exp["soc"])
                self.assertEqual(d["soh"], exp["soh"])
                self.assertEqual(d["cycle_count"], exp["cycle_count"])
                self.assertEqual(d["voltage_v"], round(mv / 1000.0, 2))
                self.assertEqual(d["model"], version)
                self.assertEqual(d["id_info"], exp["id_info"])
                self.assertEqual(d["serial"], exp["barcode"])

                self.assertEqual(d["cabinet_index"], exp["cabinet_index"])
                self.assertEqual(d["cabinet_position"], exp["position_index"])
                self.assertEqual(d["index"], exp["index"])
                self.assertEqual(d["capacity"], exp["capacity_wh"])

                self.assertEqual(struct.unpack_from("<H", payload, 2)[0], exp["bms_temp_dk"])
                self.assertEqual(struct.unpack_from("<H", payload, 4)[0], exp["electrode_a_temp_dk"])
                self.assertEqual(struct.unpack_from("<H", payload, 6)[0], exp["electrode_b_temp_dk"])
                self.assertAlmostEqual(d["bms_temp_c"], exp["bms_temp_dk"] / 10.0 - 273.15, delta=0.2)
                self.assertAlmostEqual(d["electrode_a_temp_c"], exp["electrode_a_temp_dk"] / 10.0 - 273.15, delta=0.2)
                self.assertAlmostEqual(d["electrode_b_temp_c"], exp["electrode_b_temp_dk"] / 10.0 - 273.15, delta=0.2)

                seen_flags.add(flags)

        self.assertEqual(seen_flags, {0, 1, 2, 3})

        # Half-tie rounding: raw=101 at 50 V -> 50.5 Wh; Rust f64::round() is
        # half-away-from-zero (51), and e2e.py must match (not banker's 50).
        base = _battery_wire_bytes(vectors[0], version)
        half_tie = bytearray(base)
        struct.pack_into("<H", half_tie, 8, 50_000)  # 50 V
        struct.pack_into("<H", half_tie, 16, 101)    # 1.01 Ah
        d = e2e.parse_battery_data(bytes(half_tie))
        self.assertIsNotNone(d)
        assert d is not None
        self.assertEqual(d["current_energy_wh"], 51)

        # Non-battery flag values (fault bits in low byte or high byte != 0) rejected.
        for bad in [(4, 0), (255, 0), (3, 1)]:
            bad_p = bytearray(base)
            bad_p[0], bad_p[1] = bad
            self.assertIsNone(e2e.parse_battery_data(bytes(bad_p)), f"rejected {bad}")

    def test_cabinet_water_and_phantom_nul_version(self) -> None:
        version = f"lce {_app_pkg_version()}".encode("ascii")
        # Water byte 0/1/0xFF -> parse_cabinet_state water 1/2/-1, and the
        # 0x0D probe validator accepts 0xFF immediately.
        for raw_water, want_water in [(0, 1), (1, 2), (0xFF, -1)]:
            p = _cabinet_state_wire(raw_water, version, 0)
            self.assertTrue(e2e._is_cabinet_state_payload(p), f"validator accepts water {raw_water}")
            s = e2e.parse_cabinet_state(p)
            self.assertIsNotNone(s)
            assert s is not None
            self.assertEqual(s["water"], want_water)
            self.assertEqual(s["index"], 0)
            self.assertTrue(any(ord(c) != 0 for c in (s["version"] or "")))

        # Probe validator still rejects JSON status frames / bogus state bytes.
        self.assertFalse(e2e._is_cabinet_state_payload(b'{"__time'))
        self.assertFalse(e2e._is_cabinet_state_payload(bytes([3, 0, 0, 0, 1, 65, 0])))

        # Stock-shaped phantom replies for absent indices: safe header bytes,
        # non-zero-length all-NUL version -> pass validator (no 2 s timeout),
        # rejected by parse_cabinet_state and by external version guard.
        for idx in range(4):
            phantom = _cabinet_state_wire(0, b"\x00" * len(version), idx)
            self.assertTrue(e2e._is_cabinet_state_payload(phantom), "phantom passes fast validator")
            self.assertIsNone(e2e.parse_cabinet_state(phantom), "parse_cabinet_state rejects phantom")
            self.assertFalse(any(b != 0 for b in phantom[5 : 5 + len(version)]))

        # External version-guard loop shape used in e2e.py read_accessories:
        # only cabinet 0 is real, indices 1..3 return NUL phantoms.
        kept: dict[int, dict] = {}
        for cidx in range(e2e.ACCESSORY_MAX_CABINETS):
            p = (
                _cabinet_state_wire(0xFF, version, cidx)
                if cidx == 0
                else _cabinet_state_wire(0, b"\x00" * len(version), cidx)
            )
            self.assertTrue(e2e._is_cabinet_state_payload(p))
            state = e2e.parse_cabinet_state(p)
            if state is not None and state.get("index") == cidx:
                ver = state.get("version") or ""
                if any(ord(c) != 0 for c in ver):
                    kept[cidx] = state
        self.assertEqual(set(kept), {0}, "phantoms never inflate cabinet count")
        self.assertEqual(kept[0]["water"], -1, "unknown water on present cabinet kept as -1")

        # Same p[4]=6 NUL test vector as lce-proto phantom_cabinet_is_rejected.
        raw = bytearray(12)
        raw[4] = 6
        self.assertIsNone(e2e.parse_cabinet_state(bytes(raw)))
        raw[5] = ord("v")
        raw[6] = ord("1")
        self.assertIsNotNone(e2e.parse_cabinet_state(bytes(raw)))

    def test_inverter_fan_unknown_parity(self) -> None:
        version = f"lce {_app_pkg_version()}".encode("ascii")
        # Same layout as Rust inverter_payload: state + 7 u16 exc + lp("") +
        # lp(version) + fan + index.
        for fan_raw, want_fan in [(0, 1), (1, 2), (0xFF, -1), (2, -1)]:
            p = bytes([1]) + b"\x00" * 14 + b"\x00" + _lp(version) + bytes([fan_raw, 2])
            self.assertGreaterEqual(len(p), 19)
            self.assertIn(p[0], (0, 1, 2))
            info = e2e.parse_inverter_info(p)
            self.assertIsNotNone(info)
            assert info is not None
            self.assertEqual(info["fan_state"], want_fan)
            self.assertEqual(info["index"], 2)
        # Absent inverter -> None payload -> no parsed entry.
        self.assertIsNone(e2e.parse_inverter_info(None))


if __name__ == "__main__":
    unittest.main()
