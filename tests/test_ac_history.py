"""Read-only backfill checks. Run with python -m unittest discover -s tests -p test_ac_history.py."""
import json
import tempfile
import unittest
from datetime import timezone
from decimal import Decimal
from pathlib import Path

from scripts.ac_history import combine, counter, stage


class ArchiveTest(unittest.TestCase):
    def test_alignment_and_coverage(self):
        x = {0: 10, 300: 12, 600: 12, 900: 2}
        y = {0: 4, 300: 9, 600: 9, 900: 10}
        self.assertEqual(combine([x, y]), {0: 84, 300: 0})
        with self.assertRaises(ValueError):
            combine([x, x])
        del y[300]
        self.assertEqual(combine([x, y]), {})

    def test_raw_history_stays_intact(self):
        raw = [{"t": 0, "load": -100, "pv": 0}, {"t": 300, "load": 300, "pv": 0}]
        options = dict(confirmed=True, limit_w=800)
        net = stage(raw, {0: 500}, "net", **options)
        gross = stage([dict(raw[0], load=400)], {0: 500}, "gross", **options)
        self.assertNotIn("ac_solar", raw[0])
        self.assertEqual(net[0]["load"], -100)
        self.assertEqual(net[0]["ac_solar"]["add_back"], 1)
        self.assertEqual(gross[0]["ac_solar"]["add_back"], 0)
        self.assertEqual(net[1]["ac_solar"]["power_w"], -1)
        with self.assertRaises(ValueError):
            stage(net, {0: 500}, "net", **options)
        with self.assertRaises(ValueError):
            stage(raw, {900: 500}, "net", **options)

    def test_duplicates_with_different_counter_offsets(self):
        with self.assertRaisesRegex(ValueError, "Identical production"):
            combine([{0: 1, 300: 6, 600: 21}, {0: 101, 300: 106, 600: 121}])

    def test_meter_guards(self):
        raw = dict(t=0, load=-100, pv=0)
        for mode, load, core, power, limit, confirmed in [
                ("net", -100, 0, 500, 800, False), ("net", -100, 0, 500, 0, True),
                ("gross", -100, 0, 500, 800, True), ("net", -501, 0, 500, 800, True),
                ("net", -100, 0, 801, 800, True), ("net", -100, 495, 500, 800, True),
                ("net", -100, 0, float("nan"), 800, True)]:
            with self.assertRaises(ValueError):
                stage([dict(raw, load=load, pv=core)], {0: power}, mode,
                      confirmed=confirmed, limit_w=limit)

    def test_fusion_and_sma(self):
        with tempfile.TemporaryDirectory() as tmp:
            f = Path(tmp) / "device.json"
            s = Path(tmp) / "meter.csv"
            f.write_text(json.dumps({"data": [
                {"collectTime": 0, "dataItems": {"day_cap": 0.1}},
                {"collectTime": 300000, "dataItems": {"day_cap": 0.11}},
            ]}))
            s.write_text("Time,Metering.TotWhOut\n,\n,[Wh]\n"
                         "01.01.1970 00:00:00,100\n01.01.1970 00:05:00,105\n")
            self.assertEqual(combine([counter(x, timezone.utc) for x in (f, s)]), {0: 180})

    def test_fusion_null_data_items_becomes_gap_not_crash(self):
        with tempfile.TemporaryDirectory() as tmp:
            f = Path(tmp) / "device.json"
            f.write_text(json.dumps({"data": [
                {"collectTime": 0, "dataItems": {"day_cap": 0.1}},
                {"collectTime": 300000, "dataItems": None},
                {"collectTime": 600000, "dataItems": {"day_cap": 0.2}},
            ]}))
            c = counter(f, timezone.utc)
            self.assertEqual(c, {0: Decimal("100.0"), 600: Decimal("200.0")})
            self.assertEqual(combine([c]), {})

    def test_cli_stages_once_and_rejects_overwrite_or_bad_rows(self):
        import subprocess
        import sys
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            h = base / "history.jsonl"
            s = base / "meter.csv"
            out = base / "staged.jsonl"
            h.write_text(json.dumps({"t": 0, "load": 300, "pv": 0}) + "\n")
            s.write_text("Time,Metering.TotWhOut\n,\n,[Wh]\n"
                         "01.01.1970 00:00:00,100\n01.01.1970 00:05:00,105\n")
            cmd = [sys.executable, "scripts/ac_history.py", "--zone", "+00:00",
                   "--mode", "gross", "--confirm-metering", "--external-limit-w", "800",
                   str(h), str(out), str(s)]
            first = subprocess.run(cmd, capture_output=True, text=True)
            self.assertEqual(first.returncode, 0, first.stderr)
            rows = [json.loads(line) for line in out.read_text().splitlines()]
            self.assertEqual(rows[0]["ac_solar"]["power_w"], 60.0)
            self.assertEqual(rows[0]["ac_solar"]["offline_only"], True)
            self.assertEqual(len(rows), 1)
            second = subprocess.run(cmd, capture_output=True, text=True)
            self.assertNotEqual(second.returncode, 0)
            self.assertIn("FileExistsError", second.stderr)
            bad_csv = base / "bad.csv"
            bad_csv.write_text("Time,Metering.TotWhOut\n,\n,[Wh]\n"
                               "01.01.1970 00:00:00\n")
            bad_out = base / "bad.jsonl"
            bad_cmd = [sys.executable, "scripts/ac_history.py", "--zone", "+00:00",
                       "--mode", "gross", "--confirm-metering", "--external-limit-w", "800",
                       str(h), str(bad_out), str(bad_csv)]
            bad = subprocess.run(bad_cmd, capture_output=True, text=True)
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("ValueError", bad.stderr)
            self.assertFalse(bad_out.exists())
