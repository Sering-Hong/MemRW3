import importlib.util
import json
import math
import pathlib
import tempfile
import unittest
from unittest import mock

spec = importlib.util.spec_from_file_location("history_tools", pathlib.Path(__file__).with_name("history_tools.py"))
h = importlib.util.module_from_spec(spec)
spec.loader.exec_module(h)


def series(fn, n, dt=0.005, t0=100.0):
    return [{"time_s": round(t0 + i * dt, 6), "value": fn(i)} for i in range(n)]


class Backend:
    """Mimics MemRW3 history replies (native window semantics, batch or per-variable)."""
    def __init__(self, curves, names=None, batch=True):
        self.curves = curves
        self.names = names or {}
        self.batch = batch
        self.calls = []

    def history(self, vid, args, columns):
        points = [p for p in self.curves[vid] if args.get("before_s") is None or p["time_s"] < args["before_s"]]
        end = points[-1]["time_s"] if points else 0.0
        window = [p for p in points if p["time_s"] >= end - args["seconds"]]
        kept = window[-args["limit"]:]
        out = {"variable_id": vid, "curve_name": self.names.get(vid, f"v{vid}"), "truncated": len(kept) < len(window),
               "retained_points": len(self.curves[vid])}
        if columns:
            out.update(t=[p["time_s"] for p in kept], v=[p["value"] for p in kept])
        else:
            out["points"] = kept
        return out

    def __call__(self, method, args):
        self.calls.append((method, args))
        if method == "get_history_batch" and self.batch:
            assert len(args["ids"]) * args["limit"] <= h.MAX_BATCH_POINTS
            return {"curves": [self.history(i, args, True) if i in self.curves else
                               {"variable_id": i, "error": "variable is not present in Chart"} for i in args["ids"]]}
        if method == "get_history":
            vid = args["variable_id"]
            if vid not in self.curves:
                raise ValueError("variable is not present in Chart")
            return {"variable_id": vid, "history": self.history(vid, args, False)}
        raise ValueError("operation not supported")


class SummaryTests(unittest.TestCase):
    def test_stats_and_sample_period(self):
        backend = Backend({1: series(lambda i: float(i % 10), 1000), 2: series(lambda i: 5.0, 501, dt=0.01)},
                          {1: "speed", 2: "out"})
        result = h.summarize(backend, {"ids": [1, 2], "seconds": 60})
        self.assertEqual([c["name"] for c in result["curves"]], ["speed", "out"])
        speed = result["curves"][0]
        self.assertEqual(speed["n"], 1000)
        self.assertAlmostEqual(speed["dt_median_ms"], 5.0, places=3)
        self.assertEqual(speed["min"], 0.0)
        self.assertEqual(speed["max"], 9.0)
        self.assertAlmostEqual(speed["mean"], 4.5, places=6)
        self.assertEqual(result["curves"][1]["dt_median_ms"], 10.0)
        # both curves in a single native batch request
        self.assertEqual([c[0] for c in backend.calls], ["get_history_batch"])
        json.dumps(result, allow_nan=False)

    def test_gap_detection_and_nonfinite_values(self):
        pts = series(lambda i: 1.0, 100)
        pts[50:] = [{"time_s": p["time_s"] + 0.5, "value": p["value"]} for p in pts[50:]]
        pts[10]["value"] = float("nan")
        result = h.summarize(Backend({3: pts}), {"ids": [3]})
        c = result["curves"][0]
        self.assertEqual(c["nonfinite"], 1)
        self.assertEqual(c["gaps"][0]["dur_ms"], 505.0)
        json.dumps(result, allow_nan=False)

    def test_window_is_common_overlap(self):
        a = series(lambda i: 1.0, 200, t0=100.0)
        b = series(lambda i: 2.0, 200, t0=100.2)
        result = h.summarize(Backend({1: a, 2: b}), {"ids": [1, 2], "seconds": 60})
        self.assertAlmostEqual(result["window"]["start_s"], 100.2, places=6)
        self.assertAlmostEqual(result["window"]["end_s"], a[-1]["time_s"], places=6)

    def test_segments_by_state(self):
        state = series(lambda i: 0.0 if i < 100 else (3.0 if i < 300 else 0.0), 400)
        speed = series(lambda i: 0.0 if i < 100 else (5400.0 if i < 300 else 10.0), 400)
        result = h.summarize(Backend({7: state, 8: speed}, {7: "state", 8: "speed"}),
                             {"ids": [8], "segment_by": 7})
        segs = result["segments"]
        self.assertEqual([s["value"] for s in segs["rows"]], [0.0, 3.0, 0.0])
        self.assertAlmostEqual(segs["rows"][1]["dur_ms"], 1000.0, places=3)
        col = segs["columns"].index("speed")
        self.assertEqual(segs["rows"][1]["stats"][col], [5400.0, 5400.0, 5400.0])

    def test_events_require_all_conditions_and_min_duration(self):
        speed = series(lambda i: 100.0 if 100 <= i < 160 or 300 <= i < 305 else 3000.0, 400)
        out = series(lambda i: -900.0 if 90 <= i < 170 or 300 <= i < 305 else 100.0, 400)
        result = h.summarize(Backend({1: speed, 2: out}, {1: "speed", 2: "out"}), {
            "ids": [1, 2], "min_event_ms": 100,
            "conditions": [{"id": 1, "op": "abs_le", "value": 200}, {"id": 2, "op": "abs_ge", "value": 800}]})
        ev = result["events"]
        self.assertEqual(ev["count"], 1)
        self.assertAlmostEqual(ev["rows"][0]["dur_ms"], 300.0, places=3)
        self.assertEqual(ev["rejected_short"], 1)

    def test_buckets_and_aligned_rows(self):
        backend = Backend({1: series(lambda i: float(i), 1000)})
        result = h.summarize(backend, {"ids": [1], "buckets": 10, "aligned_rows": 5})
        self.assertEqual(len(result["buckets"]["rows"]), 10)
        first = result["buckets"]["rows"][0]
        self.assertEqual(first["stats"][0][0], 0.0)
        self.assertEqual(len(result["aligned"]["t"]), 5)
        self.assertEqual(result["aligned"]["columns"], ["v1"])

    def test_missing_variable_is_reported_not_fatal(self):
        result = h.summarize(Backend({1: series(lambda i: 1.0, 10)}), {"ids": [1, 99]})
        self.assertEqual(result["missing"][0]["id"], 99)
        self.assertEqual(len(result["curves"]), 1)

    def test_older_server_falls_back_to_per_variable_reads(self):
        backend = Backend({1: series(lambda i: 1.0, 50), 2: series(lambda i: 2.0, 50)}, batch=False)
        result = h.summarize(backend, {"ids": [1, 2, 3]})
        self.assertEqual([c["mean"] for c in result["curves"]], [1.0, 2.0])
        self.assertEqual(result["missing"][0]["id"], 3)
        self.assertEqual([c[0] for c in backend.calls], ["get_history_batch"] + ["get_history"] * 3)

    def test_before_s_pages_to_older_window(self):
        backend = Backend({1: series(lambda i: float(i), 1000)})
        latest = h.summarize(backend, {"ids": [1], "seconds": 1})
        older = h.summarize(backend, {"ids": [1], "seconds": 1, "before_s": latest["window"]["start_s"]})
        self.assertLess(older["window"]["end_s"], latest["window"]["start_s"])
        self.assertLess(older["curves"][0]["max"], latest["curves"][0]["min"])

    def test_large_batches_are_split_under_native_point_cap(self):
        curves = {i: series(lambda k: 1.0, 20) for i in range(64)}
        backend = Backend(curves)
        with tempfile.TemporaryDirectory() as d, mock.patch.object(h, "export_dir", return_value=pathlib.Path(d)):
            result = h.export(backend, {"ids": list(range(64)), "limit": 10000})
        self.assertEqual(len(result["curves"]), 64)
        self.assertEqual(len(backend.calls), 4)

    def test_transport_failure_aborts_immediately(self):
        def down(method, args):
            raise ValueError("MemRW3 读取失败：connection refused")
        calls = []
        with self.assertRaisesRegex(ValueError, "connection refused"):
            h.summarize(lambda m, a: calls.append(a) or down(m, a), {"ids": [1, 2, 3]})
        self.assertEqual(len(calls), 1)

    def test_argument_validation(self):
        backend = Backend({1: series(lambda i: 1.0, 10)})
        for bad in [{"ids": []}, {"ids": [1] * 17}, {"ids": [1], "seconds": 0},
                    {"ids": [1], "conditions": [{"id": 1, "op": "bogus", "value": 1}]},
                    {"ids": [1], "buckets": 1000}]:
            with self.assertRaises(ValueError):
                h.summarize(backend, bad)


class CaptureTests(unittest.TestCase):
    def backend(self):
        caps = {
            1: {"id": 1, "condition": "state 变为等于 5", "pre_s": 0.1, "post_s": 0.3, "truncated": False,
                "curves": [{"curve": "speed", "variable": "g.speed", "comment": "转速",
                            "t": [-0.01, 0.0, 0.01, 0.02], "v": [100.0, 50.0, 900.0, 20.0]}],
                "params": [{"variable": "kp", "value": "0.1"}, {"variable": "ki", "value": "0.001"}]},
            2: {"id": 2, "curves": [], "params": [{"variable": "kp", "value": "0.2"}, {"variable": "ki", "value": "0.001"}]},
        }
        def query(method, args):
            self.assertEqual(method, "get_capture")
            if args["capture_id"] not in caps:
                raise ValueError("capture not found")
            return caps[args["capture_id"]]
        return query

    def test_capture_stats_diff_and_export(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(h, "export_dir", return_value=pathlib.Path(d)):
            result = h.capture(self.backend(), {"capture_id": 1, "compare_with": 2, "export": True})
            stats = result["curves"][0]
            self.assertEqual(stats["at_trigger"], 50.0)
            self.assertEqual(stats["max"], 900.0)
            self.assertEqual(stats["t_max_ms"], 10.0)
            self.assertNotIn("points", result)
            self.assertEqual(result["param_diff"]["changed"], [{"variable": "kp", "before": "0.2", "after": "0.1"}])
            lines = pathlib.Path(result["export_path"]).read_text(encoding="utf-8-sig").splitlines()
            self.assertEqual(lines[0], "t_rel_s,speed")
            self.assertEqual(len(lines), 5)
        with_points = h.capture(self.backend(), {"capture_id": 1, "include_points": True, "include_params": False})
        self.assertEqual(with_points["points"][0]["v"][2], 900.0)
        self.assertNotIn("params", with_points)
        with self.assertRaises(ValueError):
            h.capture(self.backend(), {"capture_id": -1})


class ExportTests(unittest.TestCase):
    def test_export_writes_aligned_csv_and_prunes(self):
        backend = Backend({1: series(lambda i: float(i), 100), 2: series(lambda i: 2.0 * i, 50, dt=0.01)},
                          {1: "a,b", 2: "out"})
        with tempfile.TemporaryDirectory() as d, mock.patch.object(h, "export_dir", return_value=pathlib.Path(d)):
            for i in range(h.KEEP_EXPORTS + 3):
                (pathlib.Path(d) / f"history-old{i:03d}.csv").write_text("x")
            result = h.export(backend, {"ids": [1, 2], "seconds": 60})
            path = pathlib.Path(result["path"])
            lines = path.read_text(encoding="utf-8-sig").splitlines()
            self.assertEqual(lines[0], 'time_s,"a,b",out')
            self.assertEqual(result["rows"], len(lines) - 1)
            self.assertEqual(lines[1].split(",")[0], "100")
            self.assertLessEqual(len(list(pathlib.Path(d).glob("history-*.csv"))), h.KEEP_EXPORTS)
            self.assertIn("curves", result)
            self.assertNotIn("rows_data", result)


if __name__ == "__main__":
    unittest.main()
