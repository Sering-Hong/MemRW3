"""Host-side history analysis for the MemRW3 MCP bridge.

Fetches raw Chart history with the existing read-only get_history query and
returns compact statistics instead of per-point JSON, so an AI client can look
at many variables in one call. Nothing here talks to the probe or the MCU.
"""
import bisect
import csv
import datetime
import math
import os
import pathlib

MAX_IDS = 16
MAX_EXPORT_IDS = 64
MAX_CONDITIONS = 8
MAX_ROWS = 200
MAX_GAPS = 10
KEEP_EXPORTS = 20
OPS = {
    "lt": lambda v, x: v < x, "le": lambda v, x: v <= x,
    "gt": lambda v, x: v > x, "ge": lambda v, x: v >= x,
    "eq": lambda v, x: v == x, "ne": lambda v, x: v != x,
    "abs_lt": lambda v, x: abs(v) < x, "abs_le": lambda v, x: abs(v) <= x,
    "abs_gt": lambda v, x: abs(v) > x, "abs_ge": lambda v, x: abs(v) >= x,
}


def export_dir():
    base = os.environ.get("LOCALAPPDATA") if os.name == "nt" else os.environ.get("XDG_STATE_HOME", os.path.expanduser("~/.local/state"))
    if not base:
        raise ValueError("local application data directory unavailable")
    return pathlib.Path(base) / "MemRW3" / "ai-export"


def num(value, digits=7):
    if value is None or not math.isfinite(value):
        return None
    return float(f"{value:.{digits}g}")


def ms(seconds):
    return round(seconds * 1000.0, 3)


def _int(args, name, default, lo, hi):
    value = args.get(name, default)
    if isinstance(value, bool) or not isinstance(value, int) or not lo <= value <= hi:
        raise ValueError(f"{name} must be an integer in [{lo},{hi}]")
    return value


def _float(args, name, default, lo, hi, open_low=False):
    value = args.get(name, default)
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ValueError(f"{name} must be a finite number")
    if value > hi or value < lo or (open_low and value <= lo):
        raise ValueError(f"{name} out of range")
    return float(value)


def _before(args):
    value = args.get("before_s")
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
        raise ValueError("before_s must be a finite number")
    return float(value)


def _ids(args, limit):
    ids = args.get("ids")
    if not isinstance(ids, list) or not 1 <= len(ids) <= limit:
        raise ValueError(f"ids must list 1..{limit} variable ids")
    if any(isinstance(i, bool) or not isinstance(i, int) or i < 0 for i in ids):
        raise ValueError("ids must be non-negative integers")
    return list(dict.fromkeys(ids))


MAX_BATCH_POINTS = 200_000  # native get_history_batch bound on ids x limit


def _float_or_nan(value):
    return float(value) if value is not None else math.nan


class Curve:
    def __init__(self, vid, history):
        """history: one native history object, in points or columns format."""
        self.id = vid
        self.name = str(history.get("curve_name") or f"v{vid}")
        self.truncated = bool(history.get("truncated"))
        self.retained = history.get("retained_points")
        self.next_before_s = history.get("next_before_s")
        if "t" in history:
            self.t = [float(t) for t in history["t"]]
            self.v = [_float_or_nan(v) for v in history["v"]]
        else:
            pts = history.get("points") or []
            self.t = [float(p["time_s"]) for p in pts]
            self.v = [_float_or_nan(p.get("value")) for p in pts]

    def clip(self, start, end):
        lo = bisect.bisect_left(self.t, start)
        hi = bisect.bisect_right(self.t, end)
        self.t, self.v = self.t[lo:hi], self.v[lo:hi]

    def value_at(self, time_s):
        """Last sample at or before time_s (sample-and-hold), None before the first sample."""
        i = bisect.bisect_right(self.t, time_s) - 1
        return self.v[i] if i >= 0 else None

    def stats(self, start=None, end=None):
        lo = 0 if start is None else bisect.bisect_left(self.t, start)
        hi = len(self.t) if end is None else bisect.bisect_left(self.t, end)
        vals = [x for x in self.v[lo:hi] if math.isfinite(x)]
        if not vals:
            return [None, None, None]
        return [num(min(vals)), num(max(vals)), num(sum(vals) / len(vals))]


def _window_args(seconds, limit, before_s):
    args = {"seconds": seconds, "limit": limit}
    if before_s is not None:
        args["before_s"] = before_s
    return args


def fetch(query, ids, seconds, limit, before_s=None):
    """All curves in as few UI frames as possible; falls back to per-variable reads on older servers."""
    curves, missing = [], []
    step = max(1, MAX_BATCH_POINTS // limit)
    try:
        for k in range(0, len(ids), step):
            reply = query("get_history_batch", dict(_window_args(seconds, limit, before_s), ids=ids[k:k + step]))
            for entry in reply.get("curves", []):
                vid = entry.get("variable_id")
                if "error" in entry:
                    missing.append({"id": vid, "error": entry["error"]})
                else:
                    curves.append(Curve(vid, entry))
        return curves, missing
    except ValueError as error:
        if "operation not supported" not in str(error):
            raise
        curves, missing = [], []
    for vid in ids:
        try:
            reply = query("get_history", dict(_window_args(seconds, limit, before_s), variable_id=vid))
            curves.append(Curve(vid, reply.get("history") or {}))
        except ValueError as error:
            text = str(error)
            # Only per-variable answers are skipped; transport or UI failures abort at once
            # instead of waiting one timeout per variable.
            if "not present in Chart" not in text and "unknown variable_id" not in text:
                raise
            missing.append({"id": vid, "error": text})
    return curves, missing


def common_window(curves, seconds):
    filled = [c for c in curves if c.t]
    if not filled:
        return None
    end = min(c.t[-1] for c in filled)
    start = max(max(c.t[0] for c in filled), end - seconds)
    return start, end


def curve_summary(c):
    finite = [x for x in c.v if math.isfinite(x)]
    out = {"id": c.id, "name": c.name, "n": len(c.t), "truncated": c.truncated,
           "nonfinite": len(c.v) - len(finite)}
    if len(c.t) >= 2:
        dts = sorted(b - a for a, b in zip(c.t, c.t[1:]))
        median = dts[len(dts) // 2]
        out["dt_median_ms"] = ms(median)
        out["dt_p95_ms"] = ms(dts[min(len(dts) - 1, int(len(dts) * 0.95))])
        out["dt_max_ms"] = ms(dts[-1])
        threshold = max(5 * median, 0.05)
        gaps = [{"at_s": round(a, 4), "dur_ms": ms(b - a)} for a, b in zip(c.t, c.t[1:]) if b - a > threshold]
        if gaps:
            out["gap_count"] = len(gaps)
            out["gaps"] = sorted(gaps, key=lambda g: -g["dur_ms"])[:MAX_GAPS]
    if finite:
        mean = sum(finite) / len(finite)
        out.update({"min": num(min(finite)), "max": num(max(finite)), "mean": num(mean),
                    "std": num(math.sqrt(sum((x - mean) ** 2 for x in finite) / len(finite))),
                    "first": num(finite[0]), "last": num(finite[-1])})
    return out


def _cap(rows):
    total = len(rows)
    return rows[-MAX_ROWS:], total


def segments(state, columns, end):
    rows, start_i = [], 0
    for i in range(1, len(state.t) + 1):
        if i < len(state.t) and state.v[i] == state.v[start_i]:
            continue
        t0 = state.t[start_i]
        t1 = state.t[i] if i < len(state.t) else end
        rows.append({"value": num(state.v[start_i]), "t0_s": round(t0, 4), "dur_ms": ms(t1 - t0),
                     "stats": [c.stats(t0, t1 if i < len(state.t) else math.inf) for c in columns]})
        start_i = i
    kept, total = _cap(rows)
    return {"by": state.name, "columns": [c.name for c in columns], "stat_order": ["min", "max", "mean"],
            "total": total, "rows": kept}


def events(conditions, curves_by_id, columns, min_ms, start, end):
    cond_curves = [curves_by_id[c["id"]] for c in conditions]
    timeline = sorted({t for c in cond_curves for t in c.t if start <= t <= end})

    def holds(t):
        for cond, curve in zip(conditions, cond_curves):
            value = curve.value_at(t)
            if value is None or not math.isfinite(value) or not OPS[cond["op"]](value, cond["value"]):
                return False
        return True

    rows, rejected, t_on = [], 0, None
    for t in timeline + [None]:
        active = t is not None and holds(t)
        if active and t_on is None:
            t_on = t
        elif not active and t_on is not None:
            t_off = t if t is not None else timeline[-1]
            if ms(t_off - t_on) >= min_ms:
                rows.append({"t0_s": round(t_on, 4), "dur_ms": ms(t_off - t_on),
                             "stats": [c.stats(t_on, t_off if t is not None else math.inf) for c in columns]})
            else:
                rejected += 1
            t_on = None
    kept, total = _cap(rows)
    return {"conditions": conditions, "min_ms": min_ms, "count": total, "rejected_short": rejected,
            "total_ms": round(sum(r["dur_ms"] for r in rows), 3), "columns": [c.name for c in columns],
            "stat_order": ["min", "max", "mean"], "rows": kept}


def _conditions(args):
    conditions = args.get("conditions", [])
    if not isinstance(conditions, list) or len(conditions) > MAX_CONDITIONS:
        raise ValueError(f"conditions must be a list of at most {MAX_CONDITIONS}")
    out = []
    for cond in conditions:
        if not isinstance(cond, dict) or set(cond) - {"id", "op", "value"} or cond.get("op") not in OPS:
            raise ValueError(f"condition needs id, op ({'/'.join(OPS)}) and value")
        vid, value = cond.get("id"), cond.get("value")
        if isinstance(vid, bool) or not isinstance(vid, int) or vid < 0:
            raise ValueError("condition id must be a non-negative integer")
        if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value):
            raise ValueError("condition value must be a finite number")
        out.append({"id": vid, "op": cond["op"], "value": value})
    return out


def summarize(query, args):
    ids = _ids(args, MAX_IDS)
    seconds = _float(args, "seconds", 30.0, 0.0, 86400.0, open_low=True)
    limit = _int(args, "limit", 10000, 1, 10000)
    buckets = _int(args, "buckets", 0, 0, MAX_ROWS)
    aligned_rows = _int(args, "aligned_rows", 0, 0, 500)
    min_event_ms = _float(args, "min_event_ms", 0.0, 0.0, 86400000.0)
    conditions = _conditions(args)
    segment_by = args.get("segment_by")
    if segment_by is not None and (isinstance(segment_by, bool) or not isinstance(segment_by, int) or segment_by < 0):
        raise ValueError("segment_by must be a variable id")

    extra = [c["id"] for c in conditions] + ([segment_by] if segment_by is not None else [])
    before_s = _before(args)
    curves, missing = fetch(query, list(dict.fromkeys(ids + extra)), seconds, limit, before_s)
    by_id = {c.id: c for c in curves}
    window = common_window(curves, seconds)
    result = {"missing": missing} if missing else {}
    if window is None:
        result["curves"] = [curve_summary(c) for c in curves]
        result["note"] = "no samples retained; add the variables to Chart and keep acquisition running"
        return result
    start, end = window
    for c in curves:
        c.clip(start, end)
    columns = [by_id[i] for i in ids if i in by_id]
    result.update({
        "window": {"start_s": round(start, 4), "end_s": round(end, 4), "span_ms": ms(end - start),
                   "note": "common overlap of all fetched curves; time_s is the acquisition timer; "
                           "pass before_s=start_s to look at the preceding window"},
        "curves": [curve_summary(c) for c in columns],
    })
    if segment_by is not None:
        if segment_by in by_id:
            result["segments"] = segments(by_id[segment_by], columns, end)
        else:
            result["segments"] = {"error": "segment_by variable has no Chart history"}
    if conditions:
        if all(c["id"] in by_id for c in conditions):
            result["events"] = events(conditions, by_id, columns, min_event_ms, start, end)
        else:
            result["events"] = {"error": "a condition variable has no Chart history"}
    if buckets:
        width = (end - start) / buckets or 1e-9
        rows = []
        for b in range(buckets):
            t0 = start + b * width
            t1 = end + 1e-12 if b == buckets - 1 else t0 + width
            rows.append({"t0_s": round(t0, 4), "stats": [c.stats(t0, t1) for c in columns]})
        result["buckets"] = {"width_ms": ms(width), "columns": [c.name for c in columns],
                             "stat_order": ["min", "max", "mean"], "rows": rows}
    if aligned_rows:
        step = (end - start) / max(aligned_rows - 1, 1)
        times = [start + k * step for k in range(aligned_rows)]
        result["aligned"] = {"columns": [c.name for c in columns], "hold": "last sample at or before t",
                             "t": [round(t, 4) for t in times],
                             "values": [[num(c.value_at(t)) if c.value_at(t) is not None else None for c in columns] for t in times]}
    return result


def _cell(value):
    return "" if value is None or not math.isfinite(value) else format(value, ".10g")


def export(query, args):
    ids = _ids(args, MAX_EXPORT_IDS)
    seconds = _float(args, "seconds", 30.0, 0.0, 86400.0, open_low=True)
    limit = _int(args, "limit", 10000, 1, 10000)
    curves, missing = fetch(query, ids, seconds, limit, _before(args))
    window = common_window(curves, seconds)
    if window is None:
        raise ValueError("no samples retained for the requested variables")
    start, end = window
    for c in curves:
        c.clip(start, end)
    directory = export_dir()
    directory.mkdir(parents=True, exist_ok=True)
    stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S-%f")[:-3]
    path = directory / f"history-{stamp}.csv"
    times = sorted({t for c in curves for t in c.t})
    cursors = [0] * len(curves)
    with open(path, "w", encoding="utf-8-sig", newline="") as handle:
        writer = csv.writer(handle)
        writer.writerow(["time_s"] + [c.name for c in curves])
        for t in times:
            row = [_cell(t)]
            for k, c in enumerate(curves):
                while cursors[k] < len(c.t) and c.t[cursors[k]] <= t:
                    cursors[k] += 1
                row.append(_cell(c.v[cursors[k] - 1]) if cursors[k] else "")
            writer.writerow(row)
    _prune(directory, "history-*.csv", path)
    result = {"path": str(path), "rows": len(times), "columns": ["time_s"] + [c.name for c in curves],
              "fill": "sample-and-hold; empty before a curve's first sample",
              "window": {"start_s": round(start, 4), "end_s": round(end, 4), "span_ms": ms(end - start)},
              "curves": [curve_summary(c) for c in curves]}
    if missing:
        result["missing"] = missing
    return result


def _prune(directory, pattern, keep_path):
    old = sorted(directory.glob(pattern), key=lambda p: (p.stat().st_mtime, p.name))
    for stale in old[:-KEEP_EXPORTS]:
        if stale != keep_path:
            try:
                stale.unlink()
            except OSError:
                pass


def _capture_curve_stats(curve):
    t, v = curve.get("t") or [], [_float_or_nan(x) for x in curve.get("v") or []]
    pairs = [(a, b) for a, b in zip(t, v) if math.isfinite(b)]
    out = {"curve": curve.get("curve"), "variable": curve.get("variable"), "comment": curve.get("comment"), "n": len(t)}
    if not pairs:
        return out
    vals = [b for _, b in pairs]
    at_zero = [b for a, b in pairs if a <= 1e-9]
    t_max = max(pairs, key=lambda p: p[1])[0]
    t_min = min(pairs, key=lambda p: p[1])[0]
    out.update({"t_first_ms": ms(pairs[0][0]), "t_last_ms": ms(pairs[-1][0]),
                "min": num(min(vals)), "t_min_ms": ms(t_min), "max": num(max(vals)), "t_max_ms": ms(t_max),
                "mean": num(sum(vals) / len(vals)), "first": num(vals[0]), "at_trigger": num(at_zero[-1]) if at_zero else None,
                "last": num(vals[-1])})
    return out


def capture(query, args):
    cid = args.get("capture_id")
    if isinstance(cid, bool) or not isinstance(cid, int) or cid < 0:
        raise ValueError("capture_id must be a non-negative integer")
    native = {"capture_id": cid}
    if args.get("curves") is not None:
        native["curves"] = args["curves"]
    data = query("get_capture", native)
    result = {k: data[k] for k in ("id", "unix_ms", "session_time_s", "condition", "pre_s", "post_s", "truncated", "note") if k in data}
    result["curves"] = [_capture_curve_stats(c) for c in data.get("curves", [])]
    params = data.get("params", [])
    if args.get("include_params", True):
        result["params"] = params
    compare = args.get("compare_with")
    if compare is not None:
        if isinstance(compare, bool) or not isinstance(compare, int) or compare < 0:
            raise ValueError("compare_with must be a capture id")
        other = {p["variable"]: p["value"] for p in query("get_capture", {"capture_id": compare, "curves": []}).get("params", [])}
        mine = {p["variable"]: p["value"] for p in params}
        result["param_diff"] = {"against": compare, "changed": [
            {"variable": k, "before": other.get(k), "after": mine.get(k)}
            for k in sorted(set(other) | set(mine)) if other.get(k) != mine.get(k)]}
    if args.get("include_points", False):
        result["points"] = [{"curve": c.get("curve"), "t": c.get("t"), "v": c.get("v")} for c in data.get("curves", [])]
    if args.get("export", False):
        curves = data.get("curves", [])
        directory = export_dir()
        directory.mkdir(parents=True, exist_ok=True)
        stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S-%f")[:-3]
        path = directory / f"capture-{cid}-{stamp}.csv"
        series = [(c.get("t") or [], [_float_or_nan(x) for x in c.get("v") or []]) for c in curves]
        times = sorted({t for ts, _ in series for t in ts})
        cursors = [0] * len(series)
        with open(path, "w", encoding="utf-8-sig", newline="") as handle:
            writer = csv.writer(handle)
            writer.writerow(["t_rel_s"] + [c.get("curve") for c in curves])
            for t in times:
                row = [_cell(t)]
                for k, (ts, vs) in enumerate(series):
                    while cursors[k] < len(ts) and ts[cursors[k]] <= t:
                        cursors[k] += 1
                    row.append(_cell(vs[cursors[k] - 1]) if cursors[k] else "")
                writer.writerow(row)
        _prune(directory, "capture-*.csv", path)
        result["export_path"] = str(path)
    result["time_note"] = "times are relative to the trigger sample (t=0); *_ms fields are milliseconds"
    return result
