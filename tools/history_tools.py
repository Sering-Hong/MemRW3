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


def _ids(args, limit):
    ids = args.get("ids")
    if not isinstance(ids, list) or not 1 <= len(ids) <= limit:
        raise ValueError(f"ids must list 1..{limit} variable ids")
    if any(isinstance(i, bool) or not isinstance(i, int) or i < 0 for i in ids):
        raise ValueError("ids must be non-negative integers")
    return list(dict.fromkeys(ids))


class Curve:
    def __init__(self, vid, reply):
        history = reply.get("history") or {}
        self.id = vid
        self.name = str(history.get("curve_name") or f"v{vid}")
        self.truncated = bool(history.get("truncated"))
        self.retained = history.get("retained_points")
        pts = history.get("points") or []
        self.t = [float(p["time_s"]) for p in pts]
        self.v = [float(p["value"]) if p.get("value") is not None else math.nan for p in pts]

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


def fetch(query, ids, seconds, limit):
    curves, missing = [], []
    for vid in ids:
        try:
            curves.append(Curve(vid, query("get_history", {"variable_id": vid, "seconds": seconds, "limit": limit})))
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
    curves, missing = fetch(query, list(dict.fromkeys(ids + extra)), seconds, limit)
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
                   "note": "common overlap of all fetched curves; time_s is the acquisition timer"},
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
    curves, missing = fetch(query, ids, seconds, limit)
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
    old = sorted(directory.glob("history-*.csv"), key=lambda p: (p.stat().st_mtime, p.name))
    for stale in old[:-KEEP_EXPORTS]:
        if stale != path:
            try:
                stale.unlink()
            except OSError:
                pass
    result = {"path": str(path), "rows": len(times), "columns": ["time_s"] + [c.name for c in curves],
              "fill": "sample-and-hold; empty before a curve's first sample",
              "window": {"start_s": round(start, 4), "end_s": round(end, 4), "span_ms": ms(end - start)},
              "curves": [curve_summary(c) for c in curves]}
    if missing:
        result["missing"] = missing
    return result
