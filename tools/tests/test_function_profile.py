import json
import os
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from zipfile import ZipFile

from tools.function_profile import hardware, run
from tools.function_profile.capture import EVENT
from tools.function_profile.run import resolve


class SymbolTests(unittest.TestCase):
    rows = [(16, "__ZN1a1fE", "a::f"), (32, "__ZN1b1fE", "b::f"), (48, "_main", "main")]

    def test_mangled_names_and_paths_resolve_to_the_same_range(self):
        for name in ("__ZN1a1fE", "_ZN1a1fE", "a::f"):
            self.assertEqual(resolve(self.rows, name), (16, 32))

    def test_unique_suffix_and_ambiguous_or_missing_name(self):
        self.assertEqual(resolve(self.rows[:1], "f")[0], 16)
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            resolve(self.rows, "f")
        with self.assertRaisesRegex(ValueError, "not found"):
            resolve(self.rows, "missing")

    def test_generic_instances_must_be_disambiguated(self):
        rows = [(4, "_a", "Value::serialize::<Writer<Vec<u8>>>"),
                (8, "_b", "Value::serialize::<Writer<String>>")]
        self.assertEqual(resolve(rows, rows[0][2]), (4, 8))
        with self.assertRaisesRegex(ValueError, "ambiguous"):
            resolve(rows, "serialize")


class ReplayTests(unittest.TestCase):
    def trace(self, version=1, extra=b"", pending=False):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        path = Path(folder.name) / "events.zip"
        meta = dict(version=version, symbols=[(16, "_a", "a"), (32, "_b", "b")],
                    settings=dict(run.DEFAULTS, cache_bytes=32, line=8, ways=2),
                    focus=None, report={"binary": "removed", "hardware": {
                        "calls": 10, "recordings": {"branch": {"counts": {"discarded_cond_branch": 0}}}}})
        events = EVENT.pack(16, 0, 8) + EVENT.pack(32, 16, 8) + EVENT.pack(36, 1, 0)
        if pending:
            meta["report"]["hardware"]["recordings"]["l1d"] = {"counts": {"loads": 30}}
            events += EVENT.pack(32, 16, 8)
        with ZipFile(path, "w") as output:
            output.writestr("metadata.json", json.dumps(meta))
            output.writestr("assembly.json", json.dumps({16: "ldr", 32: "str", 36: "cbnz"}))
            output.writestr("cold", events)
            output.writestr("repeat", events + extra)
        return path

    def setUp(self):
        self.args = SimpleNamespace(**dict.fromkeys(run.DEFAULTS), focus=None, history_bits=None,
                                    fill_window=None, cargo=os.environ.get("KEEL_TEST_CARGO", "cargo"))

    def test_replay_reuses_measurements_and_recomputes_misses_and_sites(self):
        trace = self.trace()
        before = run.replay(trace, self.args)
        self.assertEqual(before, run.replay(trace, self.args))
        self.assertEqual(before["simulation"]["repeat"]["l1d"]["misses"], 0)
        self.assertEqual(before["branch_fit"]["predicted"], 0)
        self.args.cache_bytes = 16
        self.args.ways = 1
        after = run.replay(trace, self.args)
        self.assertEqual(before["hardware"], after["hardware"])
        self.assertEqual(after["simulation"]["repeat"]["l1d"]["misses"], 2)
        self.args.focus = "b"
        focused = run.replay(trace, self.args)
        self.assertNotIn("calibration", focused)
        event = focused["simulation"]["repeat"]["l1d"]
        self.assertEqual(event["misses"], 1)
        self.assertEqual(event["top"][0]["asm"], "str")

    def test_refuse_unknown_or_damaged_traces(self):
        with self.assertRaisesRegex(ValueError, "version"):
            run.replay(self.trace(version=2), self.args)
        with self.assertRaisesRegex(ValueError, "truncated"):
            run.replay(self.trace(extra=b"x"), self.args)
        with self.assertRaisesRegex(ValueError, "branch outcome"):
            run.replay(self.trace(extra=EVENT.pack(36, 2, 0)), self.args)

    def test_fill_fit_keeps_the_requested_window_and_counts_merged_accesses(self):
        self.args.cache_bytes = 16
        self.args.ways = 1
        self.args.fill_window = 1
        report = run.replay(self.trace(pending=True), self.args)
        self.assertEqual(report["l1d_fit"]["fill_window"], 1)
        self.assertEqual(report["calibration"]["l1d"]["error"], 0)
        event = report["simulation"]["repeat"]["l1d"]
        self.assertEqual((event["fills"], event["merged"]), (2, 1))


class HardwareTests(unittest.TestCase):
    XML = """<trace-query-result><node><schema>
      <col><mnemonic>pmi-event</mnemonic></col><col><mnemonic>thread</mnemonic></col>
      <col><mnemonic>duration</mnemonic></col><col><mnemonic>metric-value</mnemonic></col>
      <col><mnemonic>core</mnemonic></col></schema>
      <row><string id="1">miss</string><thread id="2" fmt="Main Thread (0x1)"/>
        <duration id="3">50</duration><fixed-decimal>3</fixed-decimal><core id="4" fmt="CPU 1"/></row>
      <row><string ref="1"/><thread ref="2"/><duration ref="3"/>
        <fixed-decimal>5</fixed-decimal><core ref="4"/></row>
      <row><string ref="1"/><thread id="5" fmt="worker"/><duration ref="3"/>
        <fixed-decimal>99</fixed-decimal><core ref="4"/></row></node></trace-query-result>"""

    def test_references_and_main_thread_coverage(self):
        reading = hardware.counters(self.XML, ["miss"], 100)
        self.assertEqual(reading["core_ns"], {"CPU 1": 100})
        self.assertEqual(reading["counts"], {"miss": 8})
        with self.assertRaisesRegex(ValueError, "coverage"):
            hardware.counters(self.XML, ["miss"], 200)
        with self.assertRaisesRegex(ValueError, "main thread"):
            hardware.counters(self.XML, ["missing"], 100)

    def test_sum_load_and_store_misses_before_normalization(self):
        data = dict(calls=4, recordings={"l1d": {"counts": {"loads": 2, "stores": 3}}})
        row = hardware.compare(data, {"l1d": {"misses": 1}})["l1d"]
        self.assertEqual(row, {"observed": 1.25, "predicted": 1, "error": -0.25})
