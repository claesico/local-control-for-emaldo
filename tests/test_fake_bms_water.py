#!/usr/bin/env python3
"""Stdlib-only unit tests for per-cabinet water sensor settings in fake_bms.py."""

import json
import os
import sys
import tempfile
import unittest

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "emulator"))

import fake_bms  # noqa: E402


class FakeBmsWaterTest(unittest.TestCase):
    def test_parse_water_single_value_backward_compatible(self):
        self.assertEqual(fake_bms.parse_water("1000"), (1000, {}))
        self.assertEqual(fake_bms.parse_water("600"), (600, {}))
        self.assertEqual(fake_bms.parse_water("0x26B"), (0x26B, {}))
        self.assertEqual(fake_bms.parse_water(""), (1000, {}))

    def test_parse_water_per_cabinet_and_default(self):
        default, per_cab = fake_bms.parse_water("1:720,2:600")
        self.assertEqual(default, 1000)
        self.assertEqual(per_cab, {1: 720, 2: 600})
        default, per_cab = fake_bms.parse_water("default:710, 2: 619 ,*:700")
        self.assertEqual(default, 700)
        self.assertEqual(per_cab, {2: 619})

    def test_water_status_words_mixed_and_silent(self):
        old_default, old_map, old_silent, old_file = (
            fake_bms.WATER,
            fake_bms.WATER_BY_CAB,
            fake_bms.WATER_SILENT,
            fake_bms.WATER_FILE,
        )
        try:
            fake_bms.WATER, fake_bms.WATER_BY_CAB = fake_bms.parse_water("default:720,2:600")
            fake_bms.WATER_SILENT = fake_bms.parse_silent_cabs("3")
            fake_bms.WATER_FILE = ""
            self.assertEqual(fake_bms.water_status_words(1), (720, False))
            self.assertEqual(fake_bms.water_status_words(2), (600, False))
            self.assertEqual(fake_bms.water_status_words(3), (720, True))

            # Live JSON file overrides per-cab wet/dry/silent without restart.
            state = {"default": 725, "water": {"2": 595}, "silent": [1, 3]}
            self.assertEqual(fake_bms.water_status_words(1, state), (725, True))
            self.assertEqual(fake_bms.water_status_words(2, state), (595, False))
            self.assertEqual(fake_bms.water_status_words(3, state), (725, True))

            with tempfile.TemporaryDirectory() as d:
                path = os.path.join(d, "water.json")
                with open(path, "w", encoding="utf-8") as f:
                    json.dump(state, f)
                fake_bms.WATER_FILE = path
                loaded = fake_bms.read_water_file()
                self.assertEqual(loaded, state)
                self.assertEqual(fake_bms.water_status_words(2, loaded), (595, False))
        finally:
            fake_bms.WATER = old_default
            fake_bms.WATER_BY_CAB = old_map
            fake_bms.WATER_SILENT = old_silent
            fake_bms.WATER_FILE = old_file


if __name__ == "__main__":
    unittest.main()
