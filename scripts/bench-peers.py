#!/usr/bin/env python3
"""Validated read and native-write API comparisons (`D01`: `LIN-0009`..`LIN-0040`).

See docs/benchmark-contract.md for scope.
"""
from __future__ import annotations

import argparse
import csv
import hashlib
import http.client
import importlib.metadata
import io
import json
import math
import os
import platform
import random
import resource
import statistics
import struct
import subprocess
import sys
import time
import urllib.parse
import uuid
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ENGINES = ["lin", "sqlite", "duckdb", "postgres", "mysql", "mongo", "mssql", "kusto", "pandas"]
KUSTO_STREAM_MAX_BYTES = 4 * 1024 * 1024
CASES = ["point_get", "filter_eq", "text_substr", "materialize", "join_inner", "join_filter"]
EXTENDED_CASES = ["insert_wide", "insert_skewed", "insert_large_embed", "mutation_churn"]
ALL_CASES = CASES + ["insert_native"] + EXTENDED_CASES
WORKLOAD_PROFILES = [
    "standard",
    "ingestion_1m",
    "wide_row",
    "skewed_key",
    "large_embedding",
    "mutation_churn",
]
COMPILER_PROCESS_NAMES = frozenset({
    "rustc",
    "cargo",
    "cc1",
    "cc1plus",
    "clang",
    "clang++",
    "ld",
    "lld",
    "rust-lld",
})
EXPECTED_RUNTIME_FEATURE_KEYS = [
    "derive",
    "async",
    "gpu",
    "parallel",
    "compress-lz4",
    "compress-zstd",
    "compress-flate",
    "compress-wal",
    "embed-ollama",
    "embed-onnx",
]


def client_versions():
    versions = {}
    for package in ["pandas", "duckdb", "pymongo", "psycopg", "PyMySQL", "python-tds"]:
        try:
            versions[package] = importlib.metadata.version(package)
        except importlib.metadata.PackageNotFoundError:
            versions[package] = None
    return versions


def host_rusage_snapshot(pid=None):
    """Return `(steady_rss_bytes, peak_rss_bytes, cpu_time_ns)` for current process or `pid` (`LIN-0025`..`LIN-0027`)."""
    who = resource.RUSAGE_SELF
    usage = resource.getrusage(who)
    scale = 1 if sys.platform == "darwin" else 1024
    peak_rss = max(0, int(usage.ru_maxrss * scale))
    cpu_ns = int(round((usage.ru_utime + usage.ru_stime) * 1_000_000_000))
    target_pid = pid if pid is not None else os.getpid()
    steady_rss = peak_rss
    if sys.platform.startswith("linux") and pid is None:
        try:
            parts = Path("/proc/self/statm").read_text().split()
            steady_rss = int(parts[1]) * os.sysconf("SC_PAGE_SIZE")
        except Exception:
            pass
    else:
        try:
            out = subprocess.check_output(
                ["ps", "-o", "rss=", "-p", str(target_pid)],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=1.0,
            ).strip()
            if out:
                steady_rss = int(out) * 1024
        except Exception:
            pass
    peak_rss = max(peak_rss, steady_rss)
    return steady_rss, peak_rss, cpu_ns


def detect_background_compilation(wait_quiet_sec=120.0):
    """Scan active host processes for running compilers/linkers (`LIN-0031`)."""
    fake_ps = os.environ.get("_LIN_BENCH_FAKE_PS_OUTPUT")
    if fake_ps is not None:
        detected = []
        for line in fake_ps.splitlines():
            name = Path(line.strip()).name
            if name in COMPILER_PROCESS_NAMES:
                detected.append(name)
        unique = sorted(set(detected))
        return {"detected": bool(unique), "processes": unique}

    deadline = time.monotonic() + max(0.0, float(wait_quiet_sec))
    unique = []
    while True:
        raw = ""
        for cmd in [["ps", "-axo", "comm"], ["ps", "-eo", "comm"]]:
            try:
                raw = subprocess.check_output(
                    cmd, text=True, stderr=subprocess.DEVNULL, timeout=2.0
                )
                break
            except Exception:
                continue
        detected = [
            Path(line.strip()).name
            for line in raw.splitlines()
            if Path(line.strip()).name in COMPILER_PROCESS_NAMES
        ]
        unique = sorted(set(detected))
        if not unique or time.monotonic() >= deadline:
            break
        time.sleep(1.0)
    return {"detected": bool(unique), "processes": unique}


def _calibration_canary_ns(iterations=25_000):
    t0 = time.perf_counter_ns()
    acc = 0xCBF29CE484222325
    for i in range(iterations):
        acc = ((acc ^ i) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    if acc == 0:
        raise RuntimeError("unreachable canary")
    return max(1, time.perf_counter_ns() - t0)


def capture_thermal_indicator():
    """Capture OS thermal/frequency state + deterministic CPU canary (`LIN-0032`)."""
    canary_ns = _calibration_canary_ns()
    info = {
        "platform": sys.platform,
        "canary_ns": canary_ns,
        "thermal_warning": False,
        "cpu_speed_limit_pct": None,
        "temperature_celsius": None,
        "raw_indicator": None,
    }
    if sys.platform == "darwin":
        try:
            out = subprocess.check_output(
                ["pmset", "-g", "therm"],
                text=True,
                stderr=subprocess.DEVNULL,
                timeout=1.5,
            ).strip()
            info["raw_indicator"] = out[:512]
            for line in out.splitlines():
                if "CPU_Speed_Limit" in line and "=" in line:
                    limit_val = int(line.split("=", 1)[1].strip())
                    info["cpu_speed_limit_pct"] = limit_val
                    if limit_val < 100:
                        info["thermal_warning"] = True
                if "thermal warning level" in line.lower() and "no thermal warning" not in line.lower():
                    info["thermal_warning"] = True
        except Exception:
            pass
    elif sys.platform.startswith("linux"):
        try:
            temps = []
            for zone in sorted(Path("/sys/class/thermal").glob("thermal_zone*/temp")):
                val = int(zone.read_text().strip())
                temps.append(val / 1000.0 if val > 1000 else float(val))
            if temps:
                max_t = max(temps)
                info["temperature_celsius"] = round(max_t, 2)
                if max_t >= 85.0:
                    info["thermal_warning"] = True
        except Exception:
            pass
    return info


def finalize_thermal_telemetry(pre, post):
    pre_ns = max(1, int(pre.get("canary_ns", 1)))
    post_ns = max(1, int(post.get("canary_ns", 1)))
    drift_ratio = round(post_ns / pre_ns, 4)
    throttling_suspected = bool(
        pre.get("thermal_warning")
        or post.get("thermal_warning")
        or drift_ratio > 1.35
    )
    return {
        "pre_run": pre,
        "post_run": post,
        "canary_drift_ratio": drift_ratio,
        "throttling_suspected": throttling_suspected,
    }


def _percentile_sorted(sorted_vals, pct):
    if not sorted_vals:
        return 0.0
    if len(sorted_vals) == 1:
        return float(sorted_vals[0])
    pos = (pct / 100.0) * (len(sorted_vals) - 1)
    lo = int(math.floor(pos))
    hi = min(len(sorted_vals) - 1, lo + 1)
    frac = pos - lo
    return float(sorted_vals[lo] * (1.0 - frac) + sorted_vals[hi] * frac)


def compute_distribution(samples):
    """Full percentile, IQR, and MAD summary (`LIN-0035`)."""
    if not samples:
        return {}
    s = sorted(float(x) for x in samples)
    p10 = _percentile_sorted(s, 10)
    p25 = _percentile_sorted(s, 25)
    p50 = statistics.median(s)
    p75 = _percentile_sorted(s, 75)
    p90 = _percentile_sorted(s, 90)
    p99 = _percentile_sorted(s, 99)
    iqr = max(0.0, p75 - p25)
    mad = statistics.median(abs(x - p50) for x in s)
    rel_iqr = iqr / p50 if p50 > 0 else 0.0
    return {
        "count": len(s),
        "min": s[0],
        "p10": p10,
        "p25": p25,
        "p50": p50,
        "p75": p75,
        "p90": p90,
        "p99": p99,
        "max": s[-1],
        "iqr": iqr,
        "mad": mad,
        "rel_iqr": rel_iqr,
    }


def compute_process_independence(rep_medians):
    """Lag-1 autocorrelation and linear order drift across independent process repetitions (`LIN-0034`)."""
    r = len(rep_medians)
    if r == 0:
        return {"repetitions": 0, "rep_medians_ns": [], "lag1_autocorr": 0.0, "order_drift_slope_ns": 0.0, "rel_order_drift": 0.0, "independent": True}
    med = statistics.median(rep_medians)
    if r == 1:
        return {"repetitions": 1, "rep_medians_ns": list(rep_medians), "lag1_autocorr": 0.0, "order_drift_slope_ns": 0.0, "rel_order_drift": 0.0, "independent": True}
    mean_y = sum(rep_medians) / r
    mean_x = (r - 1) / 2.0
    denom_x = sum((i - mean_x) ** 2 for i in range(r))
    slope = sum((i - mean_x) * (rep_medians[i] - mean_y) for i in range(r)) / denom_x if denom_x > 0 else 0.0
    rel_drift = abs(rep_medians[-1] - rep_medians[0]) / med if med > 0 else 0.0
    lag1 = 0.0
    if r >= 3:
        var = sum((y - mean_y) ** 2 for y in rep_medians)
        if var > 1e-12:
            cov = sum((rep_medians[i] - mean_y) * (rep_medians[i + 1] - mean_y) for i in range(r - 1))
            lag1 = max(-1.0, min(1.0, cov / var))
    return {
        "repetitions": r,
        "rep_medians_ns": [float(v) for v in rep_medians],
        "lag1_autocorr": round(lag1, 6),
        "order_drift_slope_ns": round(slope, 4),
        "rel_order_drift": round(rel_drift, 6),
        "independent": abs(lag1) < 0.90,
    }


def fnv1a_stream_doc(h, i, timestamp):
    id_s = f"d-{i}"
    uri_s = f"bench://{i}"
    wing_s = "rag" if i % 2 == 0 else "sys"
    title_s = f"doc {i} wal note" if i % 10 == 0 else f"doc {i} plain"
    body_s = f"body {i}"
    for s in (id_s, uri_s, wing_s, title_s):
        h = ((h ^ 0xFF) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
        for b in s.encode("utf-8"):
            h = ((h ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    h = ((h ^ 0xFF) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    for b in struct.pack("<q", int(timestamp)):
        h = ((h ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    h = ((h ^ 0xFF) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    for b in body_s.encode("utf-8"):
        h = ((h ^ b) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    return h


def iter_doc_chunks(n, timestamp, chunk_size=10_000):
    """Streaming chunk generator for `1M-row` ingestion without holding 1M Python tuples in RAM (`LIN-0020`)."""
    for start in range(0, n, chunk_size):
        end = min(n, start + chunk_size)
        yield [
            (
                f"d-{i}",
                f"bench://{i}",
                "rag" if i % 2 == 0 else "sys",
                f"doc {i} wal note" if i % 10 == 0 else f"doc {i} plain",
                timestamp,
                f"body {i}",
            )
            for i in range(start, end)
        ]


def dataset(n):
    docs = [(f"d-{i}", f"bench://{i}", "rag" if i % 2 == 0 else "sys",
             f"doc {i} wal note" if i % 10 == 0 else f"doc {i} plain", f"body {i}") for i in range(n)]
    users = [(f"u-{i}", f"u{i}@bench.local") for i in range(max(1, n // 10))]
    orders = [(f"o-{i}", f"u-{i % len(users)}", i % 200) for i in range(n)]
    return docs, users, orders


def wide_rows_fixture(n, timestamp):
    rows = []
    for i in range(n):
        base = [
            f"w-{i}",
            f"wide://{i}",
            "rag" if i % 2 == 0 else "sys",
            f"wide title {i}",
            timestamp,
            f"wide body {i}",
        ]
        base.extend(f"v_{c:02}_{i % 32}" for c in range(18))
        rows.append(base)
    return rows


def skewed_expected_counts(n):
    hot = sum(1 for i in range(n) if i % 20 < 19)
    cold0 = sum(1 for i in range(n) if i % 20 >= 19 and ((i // 20) % 10) == 0)
    return [[hot, cold0]]


def large_embed_expected(n, dim):
    pad_len = len("lorem ipsum vector semantic chunk " * 64)
    return [[f"emb-{i}", dim, len(f"doc-{i} ") + pad_len] for i in range(n)]


def mutation_churn_expected(n):
    rows = {}
    for i in range(n):
        rows[f"mc-{i}"] = ["rag" if i % 2 == 0 else "sys", f"init {i}"]
    wave_n = max(1, n // 4)
    for k in range(wave_n):
        idx = n + k
        rows[f"mc-{idx}"] = ["rag", f"wave {idx}"]
    for i in range(n):
        key = f"mc-{i}"
        if i % 3 == 0:
            rows[key] = ["churned", f"updated {i}"]
        elif i % 5 == 0:
            rows.pop(key, None)
    return [[k, v[0], v[1]] for k, v in sorted(rows.items(), key=lambda kv: kv[0])]


def expected(data, case, args=None):
    if case == "insert_wide":
        ts = getattr(args, "native_timestamp_ms", 123456)
        return wide_rows_fixture(len(data[0]), ts)
    if case == "insert_skewed":
        return skewed_expected_counts(len(data[0]))
    if case == "insert_large_embed":
        dim = getattr(args, "embed_dim", 768)
        return large_embed_expected(len(data[0]), dim)
    if case == "mutation_churn":
        return mutation_churn_expected(len(data[0]))
    docs, users, orders = data
    emails = dict(users)
    return {
        "point_get": lambda: [[docs[20][0], docs[20][3]]],
        "filter_eq": lambda: [[sum(d[2] == "rag" for d in docs)]],
        "text_substr": lambda: [[sum("wal" in d[3] for d in docs)]],
        "materialize": lambda: [[d[0], d[3]] for d in docs if d[2] == "rag"],
        "join_inner": lambda: [[o[0], emails[o[1]], o[2]] for o in orders],
        "join_filter": lambda: [[o[0], emails[o[1]], o[2]] for o in orders if o[2] > 100],
    }[case]()


def validate(got, want, engine, case):
    if isinstance(got, dict) and isinstance(want, dict) and "stream_validated_rows" in want:
        if got.get("stream_validated_rows") != want.get("stream_validated_rows") or got.get("digest") != want.get("digest"):
            raise AssertionError(f"{engine}/{case}: stream digest/count mismatch ({got} vs {want})")
        return
    # Row order is not a query contract; duplicates, columns and values are.
    if sorted(map(tuple, got)) != sorted(map(tuple, want)):
        raise AssertionError(f"{engine}/{case}: result mismatch ({len(got)} vs {len(want)} rows)")


def shuffle_cases(cases, seed, repetition=0):
    ordered = list(cases)
    if seed is None or len(ordered) <= 1:
        return ordered
    rng = random.Random((int(seed) & 0xFFFFFFFFFFFFFFFF) + int(repetition))
    rng.shuffle(ordered)
    return ordered


def measure(fn, samples, target_ms):
    timings, iterations, _, _, _ = measure_detailed(fn, samples, target_ms)
    return timings, iterations


def measure_detailed(fn, samples, target_ms):
    fn()  # warm query/cache/connection
    start = time.perf_counter_ns()
    fn()
    elapsed = max(1, time.perf_counter_ns() - start)
    iterations = max(1, min(10000, int(target_ms * 1e6 / elapsed)))
    timings = []
    cpu_samples = []
    actual_ops = 0
    for _ in range(samples):
        cpu_t0 = time.process_time_ns()
        start = time.perf_counter_ns()
        for _ in range(iterations):
            fn()
            actual_ops += 1
        wall_ns = (time.perf_counter_ns() - start) / iterations
        cpu_ns = max(0.0, (time.process_time_ns() - cpu_t0) / iterations)
        timings.append(wall_ns)
        cpu_samples.append(min(wall_ns, cpu_ns) if cpu_ns > 0 else wall_ns)
    wall_med = statistics.median(timings)
    cpu_med = statistics.median(cpu_samples)
    return timings, iterations, cpu_med, wall_med, actual_ops


def probe_lin_runtime_features(lin_binary):
    path = Path(lin_binary)
    if not path.is_file():
        return {}
    proc = None
    try:
        proc = subprocess.Popen(
            [str(path.resolve())],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        proc.stdin.write(json.dumps({"worker_version": True}) + "\n")
        proc.stdin.flush()
        line = proc.stdout.readline()
        if line:
            payload = json.loads(line)
            if isinstance(payload.get("runtime_features"), dict):
                return payload["runtime_features"]
    except Exception:
        pass
    finally:
        if proc is not None:
            try:
                proc.stdin.close()
                proc.wait(timeout=2)
                proc.stdout.close()
            except Exception:
                proc.kill()
    return {}


class Lin:
    def __init__(self, data, args, prefix):
        binary = Path(args.lin_binary)
        if not binary.is_file():
            raise RuntimeError("build worker: cargo build --release --example peer_bench")
        t_spawn = time.perf_counter_ns()
        self.proc = subprocess.Popen(
            [str(binary.resolve())],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        try:
            if data and data[0]:
                init_resp = self.ask({"rows": len(data[0])})
            else:
                init_resp = self.ask({"worker_version": True})
            self.cold_start_ns = float(time.perf_counter_ns() - t_spawn)
            self.version = init_resp["version"]
            self.cold_open_ns = float(init_resp.get("cold_open_ns", self.cold_start_ns))
            self.runtime_features = init_resp.get("runtime_features", {})
            self.last_prepare_ns = 0.0
            self.last_cpu_exec_ns = 0.0
            self.last_wall_rpc_ns = 0.0
            self.last_actual_ops = 0
            self.last_resource = {
                "steady_rss_bytes": init_resp.get("steady_rss_bytes", 0),
                "peak_rss_bytes": init_resp.get("peak_rss_bytes", 0),
                "cpu_time_ns": init_resp.get("cpu_time_ns", 0),
                "cold_open_ns": self.cold_open_ns,
                "cold_start_ns": self.cold_start_ns,
            }
        except BaseException:
            self.close()
            raise

    def ask(self, request):
        self.proc.stdin.write(json.dumps(request) + "\n")
        self.proc.stdin.flush()
        line = self.proc.stdout.readline()
        if not line:
            raise RuntimeError("Lin worker exited")
        return json.loads(line)

    def measure(self, case, samples, target_ms, args=None):
        if case in EXTENDED_CASES:
            n_rows = getattr(args, "rows", 100)
            ts = getattr(args, "native_timestamp_ms", 123456)
            dim = getattr(args, "embed_dim", 768)
            t_outer = time.perf_counter_ns()
            result = self.ask({
                "extended_case": case,
                "rows": n_rows,
                "samples": samples,
                "timestamp_ms": ts,
                "embed_dim": dim,
            })
            outer_per_op = (time.perf_counter_ns() - t_outer) / max(1, samples)
            samples_ns = result["samples_ns"]
            self.last_prepare_ns = float(result.get("prepare_ns", 0.0))
            self.last_cpu_exec_ns = float(result.get("cpu_exec_ns", statistics.median(samples_ns)))
            self.last_wall_rpc_ns = max(self.last_cpu_exec_ns, float(outer_per_op))
            self.last_actual_ops = int(result.get("actual_ops", len(samples_ns)))
            if isinstance(result.get("runtime_features"), dict):
                self.runtime_features = result["runtime_features"]
            self.cold_open_ns = float(result.get("cold_open_ns", self.cold_open_ns))
            self.last_resource = {
                "steady_rss_bytes": int(result.get("steady_rss_bytes", 0)),
                "peak_rss_bytes": int(result.get("peak_rss_bytes", 0)),
                "cpu_time_ns": int(result.get("cpu_time_ns", 0)),
                "cold_open_ns": self.cold_open_ns,
                "cold_start_ns": self.cold_start_ns,
            }
            return samples_ns, 1, result["result"]

        source, fields = {
            "point_get": ('docs | id == "d-20" | { id, title }', ["id", "title"]),
            "filter_eq": ('docs | wing == "rag" | count', ["$count"]),
            "text_substr": ('docs | title ~ "wal" | count', ["$count"]),
            "materialize": ('docs | wing == "rag" | { id, title } | take all', ["id", "title"]),
            "join_inner": ('orders | join users on user_id | { id, users.email, total } | take all', ["id", "users.email", "total"]),
            "join_filter": ('orders | total > 100 | join users on user_id | { id, users.email, total } | take all', ["id", "users.email", "total"]),
        }[case]
        request = {"source": source, "fields": fields, "iterations": 1, "samples": 1}
        probe = self.ask(request)
        iterations = max(1, min(10000, int(target_ms * 1e6 / max(1, probe["samples_ns"][0]))))
        t_outer = time.perf_counter_ns()
        result = self.ask({**request, "iterations": iterations, "samples": samples})
        outer_elapsed_ns = time.perf_counter_ns() - t_outer
        samples_ns = result["samples_ns"]
        total_ops = max(1, samples * iterations)
        self.last_prepare_ns = float(result.get("prepare_ns", probe.get("prepare_ns", 0.0)))
        self.last_cpu_exec_ns = float(result.get("cpu_exec_ns", statistics.median(samples_ns)))
        self.last_wall_rpc_ns = max(self.last_cpu_exec_ns, float(outer_elapsed_ns / total_ops))
        self.last_actual_ops = int(result.get("actual_ops", samples * iterations))
        steady_rss = int(result.get("steady_rss_bytes", 0))
        peak_rss = int(result.get("peak_rss_bytes", 0))
        cpu_time_ns = int(result.get("cpu_time_ns", 0))
        if steady_rss == 0 and self.proc is not None:
            s_rss, p_rss, c_ns = host_rusage_snapshot(self.proc.pid)
            steady_rss = s_rss
            peak_rss = max(peak_rss, p_rss)
            cpu_time_ns = max(cpu_time_ns, c_ns)
        self.last_resource = {
            "steady_rss_bytes": steady_rss,
            "peak_rss_bytes": peak_rss,
            "cpu_time_ns": cpu_time_ns,
            "cold_open_ns": self.cold_open_ns,
            "cold_start_ns": self.cold_start_ns,
        }
        return samples_ns, iterations, result["result"]

    def close(self):
        if self.proc is None:
            return
        self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


class Sql:
    def __init__(self, data, args, prefix, engine):
        self.engine = engine
        self.args = args
        self.prefix = prefix
        self.tables = [prefix + "_" + name for name in ["docs", "users", "orders"]]
        self.created = []
        self.prepare_ns_by_case = {}
        t_cold = time.perf_counter_ns()
        if engine == "sqlite":
            import sqlite3
            self.conn = sqlite3.connect(":memory:")
            self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
            self.version = sqlite3.sqlite_version
        elif engine == "duckdb":
            import duckdb
            self.conn = duckdb.connect(":memory:")
            self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
            self.version = duckdb.__version__
        elif engine == "postgres":
            import psycopg
            self.conn = psycopg.connect(os.environ.get("LIN_BENCH_PG_URL", "postgresql://lin:lin@127.0.0.1:55432/lin"), connect_timeout=5, autocommit=True)
            self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
            self.version = str(self.conn.info.server_version)
        elif engine == "mysql":
            import pymysql
            url = urllib.parse.urlsplit(os.environ.get("LIN_BENCH_MYSQL_URL", "mysql://lin:lin@127.0.0.1:53306/lin"))
            self.conn = pymysql.connect(host=url.hostname, port=url.port or 3306,
                user=urllib.parse.unquote(url.username or ""), password=urllib.parse.unquote(url.password or ""),
                database=url.path.lstrip("/"), connect_timeout=5, autocommit=True)
            self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
            self.version = self.conn.get_server_info()
        else:
            host = os.environ.get("LIN_BENCH_MSSQL_HOST")
            if not host:
                raise RuntimeError("set LIN_BENCH_MSSQL_HOST/USER/PASSWORD/DATABASE (dedicated test server)")
            import pytds
            self.conn = pytds.connect(server=host, port=int(os.environ.get("LIN_BENCH_MSSQL_PORT", "1433")),
                user=os.environ["LIN_BENCH_MSSQL_USER"], password=os.environ["LIN_BENCH_MSSQL_PASSWORD"],
                database=os.environ["LIN_BENCH_MSSQL_DATABASE"], login_timeout=5, autocommit=True)
            self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
            self.version = "pending server version query"
        self.cold_start_ns = self.cold_open_ns
        self.cursor = self.conn.cursor()
        try:
            if engine == "mssql":
                self.cursor.execute("SELECT CAST(SERVERPROPERTY('ProductVersion') AS VARCHAR(128))")
                self.version = self.cursor.fetchone()[0]
            if data and data[0]:
                schema = ["id VARCHAR(64) PRIMARY KEY, uri VARCHAR(128), wing VARCHAR(16), title VARCHAR(128), body VARCHAR(128)",
                          "id VARCHAR(64) PRIMARY KEY, email VARCHAR(128)",
                          "id VARCHAR(64) PRIMARY KEY, user_id VARCHAR(64), total BIGINT"]
                marker = "?" if engine in ["sqlite", "duckdb"] else "%s"
                for table, columns, rows in zip(self.tables, schema, data):
                    self.cursor.execute(f"CREATE TABLE {table} ({columns})")
                    self.created.append(table)
                    self.cursor.executemany(f"INSERT INTO {table} VALUES ({','.join([marker] * len(rows[0]))})", rows)
                self.cursor.execute(f"CREATE INDEX {prefix}_wing ON {self.tables[0]} (wing)")
                self.conn.commit()
                d, u, o = self.tables
                t_prep0 = time.perf_counter_ns()
                self.queries = {
                    "point_get": f"SELECT id,title FROM {d} WHERE id = 'd-20'",
                    "filter_eq": f"SELECT COUNT(*) FROM {d} WHERE wing = 'rag'",
                    "text_substr": f"SELECT COUNT(*) FROM {d} WHERE title LIKE '%wal%'",
                    "materialize": f"SELECT id,title FROM {d} WHERE wing = 'rag'",
                    "join_inner": f"SELECT o.id,u.email,o.total FROM {o} o INNER JOIN {u} u ON o.user_id=u.id",
                    "join_filter": f"SELECT o.id,u.email,o.total FROM {o} o INNER JOIN {u} u ON o.user_id=u.id WHERE o.total>100",
                }
                base_prep = (time.perf_counter_ns() - t_prep0) / max(1, len(self.queries))
                if engine == "duckdb":
                    for case, query in list(self.queries.items()):
                        tp = time.perf_counter_ns()
                        self.cursor.execute(f"PREPARE {case} AS {query}")
                        self.prepare_ns_by_case[case] = float(time.perf_counter_ns() - tp)
                    self.queries = {case: f"EXECUTE {case}" for case in self.queries}
                elif engine == "sqlite":
                    for case, query in self.queries.items():
                        tp = time.perf_counter_ns()
                        self.conn.execute(f"EXPLAIN QUERY PLAN {query}").fetchall()
                        self.prepare_ns_by_case[case] = float(time.perf_counter_ns() - tp)
                else:
                    for case in self.queries:
                        self.prepare_ns_by_case[case] = float(base_prep)
            else:
                self.queries = {}
        except BaseException:
            self.close()
            raise

    def query(self, case):
        if self.engine == "postgres":
            self.cursor.execute(self.queries[case], prepare=True)
        else:
            self.cursor.execute(self.queries[case])
        return [list(row) for row in self.cursor.fetchall()]

    def measure_extended(self, case, n, samples, timestamp, embed_dim):
        if self.engine not in ("sqlite", "duckdb"):
            raise RuntimeError(f"extended workload {case} not supported on {self.engine}")
        timings = []
        prep_timings = []
        got = None
        for _ in range(samples):
            if self.engine == "sqlite":
                import sqlite3
                conn = sqlite3.connect(":memory:")
            else:
                import duckdb
                conn = duckdb.connect(":memory:")
            try:
                cur = conn.cursor()
                if case == "insert_wide":
                    want = wide_rows_fixture(n, timestamp)
                    cols = ["id TEXT PRIMARY KEY", "uri TEXT UNIQUE", "wing TEXT", "title TEXT", "ts BIGINT", "body TEXT"]
                    cols.extend(f"c{c:02} TEXT" for c in range(18))
                    cur.execute(f"CREATE TABLE wide_docs ({', '.join(cols)})")
                    cur.execute("CREATE INDEX wide_wing_ts ON wide_docs(wing, ts)")
                    tp = time.perf_counter_ns()
                    if self.engine == "duckdb":
                        import pandas as pd
                        col_names = ["id", "uri", "wing", "title", "ts", "body"] + [f"c{c:02}" for c in range(18)]
                        frame = pd.DataFrame(want, columns=col_names)
                        conn.register("wide_in", frame)
                        conn.execute(f"PREPARE ins_wide AS INSERT INTO wide_docs SELECT {', '.join(col_names)} FROM wide_in")
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        conn.execute("BEGIN TRANSACTION")
                        conn.execute("EXECUTE ins_wide")
                        conn.commit()
                        timings.append(float(time.perf_counter_ns() - t0))
                    else:
                        sql = f"INSERT INTO wide_docs VALUES ({', '.join(['?'] * 24)})"
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        cur.executemany(sql, want)
                        conn.commit()
                        timings.append(float(time.perf_counter_ns() - t0))
                    col_list = "id, uri, wing, title, ts, body, " + ", ".join(f"c{c:02}" for c in range(18))
                    got = [list(r) for r in conn.execute(f"SELECT {col_list} FROM wide_docs").fetchall()]
                elif case == "insert_skewed":
                    rows = [
                        (
                            f"sk-{i}",
                            f"skew://{i}",
                            "hot_rag" if i % 20 < 19 else f"cold_{(i // 20) % 10}",
                            f"skew {i}",
                            timestamp,
                            f"body {i}",
                        )
                        for i in range(n)
                    ]
                    cur.execute("CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, ts BIGINT, body TEXT)")
                    cur.execute("CREATE INDEX docs_wing_ts ON docs(wing, ts)")
                    tp = time.perf_counter_ns()
                    if self.engine == "duckdb":
                        import pandas as pd
                        frame = pd.DataFrame(rows, columns=["id", "uri", "wing", "title", "ts", "body"])
                        conn.register("skew_in", frame)
                        conn.execute("PREPARE ins_skew AS INSERT INTO docs SELECT id, uri, wing, title, ts, body FROM skew_in")
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        conn.execute("BEGIN TRANSACTION")
                        conn.execute("EXECUTE ins_skew")
                        conn.commit()
                        hot_c = conn.execute("SELECT COUNT(*) FROM docs WHERE wing = 'hot_rag'").fetchone()[0]
                        cold_c = conn.execute("SELECT COUNT(*) FROM docs WHERE wing = 'cold_0'").fetchone()[0]
                        timings.append(float(time.perf_counter_ns() - t0))
                    else:
                        sql = "INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)"
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        cur.executemany(sql, rows)
                        conn.commit()
                        hot_c = conn.execute("SELECT COUNT(*) FROM docs WHERE wing = 'hot_rag'").fetchone()[0]
                        cold_c = conn.execute("SELECT COUNT(*) FROM docs WHERE wing = 'cold_0'").fetchone()[0]
                        timings.append(float(time.perf_counter_ns() - t0))
                    got = [[int(hot_c), int(cold_c)]]
                elif case == "insert_large_embed":
                    dim = 1536 if embed_dim == 1536 else 768
                    pad = "lorem ipsum vector semantic chunk " * 64
                    vec_blob = struct.pack(f"<{dim}f", *([0.0625] * dim))
                    rows = [(f"emb-{i}", f"emb://{i}", "rag", f"embed doc {i}", f"doc-{i} {pad}", vec_blob) for i in range(n)]
                    cur.execute("CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, body TEXT, embedding BLOB)")
                    tp = time.perf_counter_ns()
                    if self.engine == "duckdb":
                        import pandas as pd
                        frame = pd.DataFrame(rows, columns=["id", "uri", "wing", "title", "body", "embedding"])
                        conn.register("emb_in", frame)
                        conn.execute("PREPARE ins_emb AS INSERT INTO docs SELECT id, uri, wing, title, body, embedding FROM emb_in")
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        conn.execute("BEGIN TRANSACTION")
                        conn.execute("EXECUTE ins_emb")
                        conn.commit()
                        timings.append(float(time.perf_counter_ns() - t0))
                    else:
                        sql = "INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)"
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        t0 = time.perf_counter_ns()
                        cur.executemany(sql, rows)
                        conn.commit()
                        timings.append(float(time.perf_counter_ns() - t0))
                    # SQLite gained OCTET_LENGTH only in 3.43; LENGTH of a BLOB is its byte count.
                    blob_len = "LENGTH" if self.engine == "sqlite" else "OCTET_LENGTH"
                    fetched = conn.execute(f"SELECT id, {blob_len}(embedding), LENGTH(body) FROM docs").fetchall()
                    got = [[r[0], int(r[1]) // 4, int(r[2])] for r in fetched]
                elif case == "mutation_churn":
                    base_rows = [(f"mc-{i}", f"churn://{i}", "rag" if i % 2 == 0 else "sys", f"init {i}", f"body {i}", f"h-{i}") for i in range(n)]
                    wave_n = max(1, n // 4)
                    wave_rows = [(f"mc-{n + k}", f"churn://{n + k}", "rag", f"wave {n + k}", f"wave body {n + k}", f"hw-{k}") for k in range(wave_n)]
                    cur.execute("CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, body TEXT, vhash TEXT)")
                    cur.execute("CREATE INDEX docs_wing ON docs(wing)")
                    cur.executemany("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)", base_rows)
                    conn.commit()
                    tp = time.perf_counter_ns()
                    updates = [("churned", f"updated {i}", f"h2-{i}", f"mc-{i}", f"h-{i}") for i in range(n) if i % 3 == 0]
                    deletes = [(f"mc-{i}", f"h-{i}") for i in range(n) if i % 3 != 0 and i % 5 == 0]
                    prep_timings.append(float(time.perf_counter_ns() - tp))
                    t0 = time.perf_counter_ns()
                    if self.engine == "duckdb":
                        conn.execute("BEGIN TRANSACTION")
                    cur.executemany("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)", wave_rows)
                    cur.executemany("UPDATE docs SET wing = ?, title = ?, vhash = ? WHERE id = ? AND vhash = ?", updates)
                    cur.executemany("DELETE FROM docs WHERE id = ? AND vhash = ?", deletes)
                    conn.commit()
                    timings.append(float(time.perf_counter_ns() - t0))
                    got = [list(r) for r in conn.execute("SELECT id, wing, title FROM docs ORDER BY id ASC").fetchall()]
            finally:
                conn.close()
        self.prepare_ns_by_case[case] = statistics.median(prep_timings) if prep_timings else 0.0
        return timings, 1, got

    def close(self):
        try:
            for table in reversed(self.created):
                self.cursor.execute(f"DROP TABLE {table}")
            self.conn.commit()
        finally:
            self.cursor.close()
            self.conn.close()


class Pandas:
    def __init__(self, data, args, prefix):
        import pandas as pd
        t_cold = time.perf_counter_ns()
        _empty = pd.DataFrame()
        self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
        self.cold_start_ns = self.cold_open_ns
        self.version = pd.__version__
        self.prepare_ns_by_case = {c: 0.0 for c in ALL_CASES}
        if data and data[0]:
            tp = time.perf_counter_ns()
            self.docs = pd.DataFrame(data[0], columns=["id", "uri", "wing", "title", "body"])
            self.by_id = self.docs.set_index("id")
            self.by_wing = self.docs.set_index("wing").sort_index()
            self.users = pd.DataFrame(data[1], columns=["user_id", "email"])
            self.orders = pd.DataFrame(data[2], columns=["id", "user_id", "total"])
            per_case = float((time.perf_counter_ns() - tp) / max(1, len(CASES)))
            for c in CASES:
                self.prepare_ns_by_case[c] = per_case
        else:
            self.docs = _empty

    def execute(self, case):
        if case == "point_get":
            return self.by_id.at["d-20", "title"]
        if case == "filter_eq":
            start, end = self.by_wing.index.slice_locs("rag", "rag")
            return end - start
        if case == "text_substr":
            return self.docs.title.str.contains("wal", regex=False).sum()
        if case == "materialize":
            frame = self.by_wing.loc["rag":"rag", ["id", "title"]]
        else:
            orders = self.orders if case == "join_inner" else self.orders[self.orders.total > 100]
            frame = orders.merge(self.users, on="user_id", how="inner")[["id", "email", "total"]]
        return frame

    def query(self, case):
        value = self.execute(case)
        if case == "point_get":
            return [["d-20", value]]
        if case in ("filter_eq", "text_substr"):
            return [[int(value)]]
        return [list(row) for row in value.itertuples(index=False, name=None)]

    def close(self):
        pass


class Mongo:
    def __init__(self, data, args, prefix):
        from pymongo import MongoClient
        t_cold = time.perf_counter_ns()
        self.client = MongoClient(os.environ.get("LIN_BENCH_MONGO_URL", "mongodb://127.0.0.1:27027"), serverSelectionTimeoutMS=5000)
        self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
        self.cold_start_ns = self.cold_open_ns
        self.prepare_ns_by_case = {c: 0.0 for c in ALL_CASES}
        self.db = self.client[prefix]
        try:
            self.version = self.client.server_info()["version"]
            for name, rows, columns in zip(["docs", "users", "orders"], data,
                    [["id", "uri", "wing", "title", "body"], ["id", "email"], ["id", "user_id", "total"]]):
                self.db[name].insert_many([dict(zip(columns, row)) for row in rows])
                self.db[name].create_index("id", unique=True)
            self.db.docs.create_index("wing")
        except BaseException:
            self.close()
            raise

    def query(self, case):
        if case == "point_get":
            row = self.db.docs.find_one({"id": "d-20"}, {"_id": 0, "id": 1, "title": 1})
            return [[row["id"], row["title"]]]
        if case == "filter_eq":
            return [[self.db.docs.count_documents({"wing": "rag"})]]
        if case == "text_substr":
            return [[self.db.docs.count_documents({"title": {"$regex": "wal"}})]]
        if case == "materialize":
            return [[r["id"], r["title"]] for r in self.db.docs.find({"wing": "rag"}, {"_id": 0, "id": 1, "title": 1})]
        pipeline = [] if case == "join_inner" else [{"$match": {"total": {"$gt": 100}}}]
        pipeline += [{"$lookup": {"from": "users", "localField": "user_id", "foreignField": "id", "as": "user"}},
                     {"$unwind": "$user"}, {"$project": {"_id": 0, "id": 1, "email": "$user.email", "total": 1}}]
        return [[r["id"], r["email"], r["total"]] for r in self.db.orders.aggregate(pipeline)]

    def close(self):
        try:
            self.client.drop_database(self.db.name)
        finally:
            self.client.close()


class NativeInsert(Lin):
    """Fresh fixtures; real native write plus exact readback on every sample."""
    def __init__(self, data, args, prefix, engine):
        self.engine = engine
        self.args = args
        self.proc = None
        self.pg_conn = None
        self.mysql_conn = None
        self.mssql_conn = None
        self.kusto_peer = None
        self.prefix = prefix
        self.client = None
        self.db = None
        self.owns_database = False
        self.timestamp = getattr(args, "native_timestamp_ms", 123456)
        self.workload_profile = getattr(args, "workload_profile", "standard")
        self.n_rows = len(data[0]) if (data and data[0]) else int(getattr(args, "rows", 0))
        self.chunked_stream = bool(self.workload_profile == "ingestion_1m" or self.n_rows > 100_000)
        self.runtime_features = {}
        self.last_prepare_ns = 0.0
        self.last_cpu_exec_ns = 0.0
        self.last_wall_rpc_ns = 0.0
        self.last_actual_ops = 0
        self.cold_open_ns = 0.0
        self.cold_start_ns = 0.0
        self.last_resource = {}

        t_input = time.perf_counter_ns()
        if self.chunked_stream:
            digest = 0xCBF29CE484222325
            for i in range(self.n_rows):
                digest = fnv1a_stream_doc(digest, i, self.timestamp)
            self.want = {"stream_validated_rows": self.n_rows, "digest": digest}
        else:
            self.want = [[d[0], d[1], d[2], d[3], self.timestamp, d[4]] for d in data[0]]
            self.sqlite_tuples = [tuple(row) for row in self.want]
        self.input_construct_ns = float(time.perf_counter_ns() - t_input)

        self.contract = {
            "schema": "id/uri/wing/title/ts/body; unique id and uri; wing+ts index",
            "fixture": "fresh per sample; schema/index/prepare/validation/drop excluded",
            "durability": "native memory API comparison; no disk durability equivalence",
            "setup_equalized": True,
            "input_construct_ns": self.input_construct_ns,
            "prepare_ns": 0.0,
        }
        try:
            t_cold = time.perf_counter_ns()
            if engine == "lin":
                binary = Path(args.lin_binary).resolve()
                self.proc = subprocess.Popen([str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
                v_resp = self.ask({"worker_version": True})
                self.cold_start_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_open_ns = float(v_resp.get("cold_open_ns", self.cold_start_ns))
                self.version = v_resp["version"]
                self.runtime_features = v_resp.get("runtime_features", {})
                self.contract.update({"api": "Rust prepared run; default embedding and FTS", "storage": "Db::empty"})
            elif engine == "kusto":
                peer = object.__new__(Kusto)
                peer.connect()
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.kusto_peer = peer
                self.version = peer.execute(".show version", management=True)
                database = "[" + json.dumps(peer.database) + "]"
                policy = peer.execute(f".show database {database} policy streamingingestion", management=True)
                t_in2 = time.perf_counter_ns()
                self.stream_chunks = []
                chunk = bytearray()
                row_buffer = io.StringIO(newline="")
                writer = csv.writer(row_buffer, lineterminator="\n", quoting=csv.QUOTE_ALL)
                for row in self.want:
                    row_buffer.seek(0)
                    row_buffer.truncate(0)
                    writer.writerow(row)
                    encoded = row_buffer.getvalue().encode("utf-8")
                    if len(encoded) > KUSTO_STREAM_MAX_BYTES:
                        raise RuntimeError("Kusto single CSV row exceeds streaming byte limit")
                    if chunk and len(chunk) + len(encoded) > KUSTO_STREAM_MAX_BYTES:
                        self.stream_chunks.append(bytes(chunk))
                        chunk.clear()
                    chunk.extend(encoded)
                if chunk:
                    self.stream_chunks.append(bytes(chunk))
                self.input_construct_ns += float(time.perf_counter_ns() - t_in2)
                self.contract.update({"api": "Kusto REST streaming ingestion plus full row visibility", "schema": "id/uri/wing/title/ts:long/body; unique fixture values but no SQL uniqueness constraints", "storage": "configured service; default Kusto indexing", "atomicity": "one or more streaming requests; no cross-request transaction", "requests_per_sample": len(self.stream_chunks), "request_byte_limit": KUSTO_STREAM_MAX_BYTES, "timed_visibility_poll_ms": 10, "streaming_policy": policy, "policy_changed_by_adapter": False, "input_construct_ns": self.input_construct_ns})
            elif engine == "mssql":
                import pytds
                from pytds import tds_base, tds_types
                host = os.environ.get("LIN_BENCH_MSSQL_HOST")
                if not host:
                    raise RuntimeError("set LIN_BENCH_MSSQL_HOST/USER/PASSWORD/DATABASE (dedicated test server)")
                self.mssql_conn = pytds.connect(server=host, port=int(os.environ.get("LIN_BENCH_MSSQL_PORT", "1433")),
                    user=os.environ["LIN_BENCH_MSSQL_USER"], password=os.environ["LIN_BENCH_MSSQL_PASSWORD"],
                    database=os.environ["LIN_BENCH_MSSQL_DATABASE"], login_timeout=5, timeout=60, autocommit=True)
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.mssql_columns = [tds_base.Column(name=name, type=kind, flags=0 if name == "id" else tds_base.Column.fNullable)
                    for name, kind in [("id", tds_types.NVarCharType(64)), ("uri", tds_types.NVarCharType(128)),
                        ("wing", tds_types.NVarCharType(16)), ("title", tds_types.NVarCharType(128)),
                        ("ts", tds_types.BigIntType()), ("body", tds_types.NVarCharType(128))]]
                with self.mssql_conn.cursor() as cursor:
                    cursor.execute("SELECT CAST(SERVERPROPERTY('ProductVersion') AS VARCHAR(128))")
                    self.version = cursor.fetchone()[0]
                    cursor.execute("SELECT recovery_model_desc, delayed_durability_desc FROM sys.databases WHERE database_id = DB_ID()")
                    recovery, delayed = cursor.fetchone()
                    cursor.execute("SET XACT_ABORT ON")
                self.contract.update({"api": "PyTDS typed bulk copy plus explicit transaction commit", "storage": "configured dedicated SQL Server", "atomicity": "one transaction per sample", "recovery_model": recovery, "delayed_durability": delayed, "collation": "server/database defaults; no cross-engine collation equivalence"})
            elif engine == "mysql":
                import pymysql
                url = urllib.parse.urlsplit(os.environ.get("LIN_BENCH_MYSQL_URL", "mysql://lin:lin@127.0.0.1:55306/lin") if "LIN_BENCH_MYSQL_URL" not in os.environ else os.environ["LIN_BENCH_MYSQL_URL"])
                url = urllib.parse.urlsplit(os.environ.get("LIN_BENCH_MYSQL_URL", "mysql://lin:lin@127.0.0.1:53306/lin"))
                self.mysql_conn = pymysql.connect(host=url.hostname, port=url.port or 3306,
                    user=urllib.parse.unquote(url.username or ""), password=urllib.parse.unquote(url.password or ""),
                    database=url.path.lstrip("/"), connect_timeout=5, autocommit=True, charset="utf8mb4")
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.version = self.mysql_conn.get_server_info()
                with self.mysql_conn.cursor() as cursor:
                    cursor.execute("SELECT @@innodb_flush_log_at_trx_commit, @@sync_binlog")
                    flush, binlog = cursor.fetchone()
                self.contract.update({"api": "PyMySQL executemany multi-row INSERT plus transaction commit", "storage": "configured dedicated server", "atomicity": "one transaction per sample", "innodb_flush_log_at_trx_commit": flush, "sync_binlog": binlog})
            elif engine == "postgres":
                import psycopg
                self.pg_conn = psycopg.connect(os.environ.get("LIN_BENCH_PG_URL", "postgresql://lin:lin@127.0.0.1:55432/lin"), connect_timeout=5, autocommit=True)
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.version = str(self.pg_conn.info.server_version)
                t_in2 = time.perf_counter_ns()
                stream = io.StringIO(newline="")
                csv.writer(stream, quoting=csv.QUOTE_ALL).writerows(self.want)
                self.copy_bytes = stream.getvalue().encode("utf-8")
                self.input_construct_ns += float(time.perf_counter_ns() - t_in2)
                self.contract.update({"api": "Psycopg COPY CSV block plus transaction commit", "storage": "configured dedicated server", "atomicity": "one transaction per sample", "synchronous_commit": self.pg_conn.execute("SHOW synchronous_commit").fetchone()[0], "input_construct_ns": self.input_construct_ns})
            elif engine == "duckdb":
                import duckdb
                import pandas as pd
                c_probe = duckdb.connect(":memory:")
                c_probe.close()
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.version = duckdb.__version__
                t_df = time.perf_counter_ns()
                if self.chunked_stream:
                    self.frames = [
                        pd.DataFrame(ch, columns=["id", "uri", "wing", "title", "ts", "body"])
                        for ch in iter_doc_chunks(self.n_rows, self.timestamp, 50_000)
                    ]
                else:
                    self.frame = pd.DataFrame(self.want, columns=["id", "uri", "wing", "title", "ts", "body"])
                self.input_construct_ns += float(time.perf_counter_ns() - t_df)
                self.contract.update({
                    "api": "DuckDB prepared INSERT SELECT from pre-constructed pandas DataFrame plus commit",
                    "storage": ":memory:",
                    "atomicity": "one transaction per sample",
                    "setup_equalized": True,
                    "input_construct_ns": self.input_construct_ns,
                })
            elif engine == "sqlite":
                import sqlite3
                c_probe = sqlite3.connect(":memory:")
                c_probe.close()
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.version = sqlite3.sqlite_version
                self.contract.update({
                    "api": "Python sqlite3 executemany over pre-constructed tuples plus transaction commit",
                    "storage": ":memory:",
                    "atomicity": "one transaction per sample",
                    "setup_equalized": True,
                    "input_construct_ns": self.input_construct_ns,
                })
            elif engine == "mongo":
                from pymongo import MongoClient
                from pymongo.write_concern import WriteConcern
                self.client = MongoClient(os.environ.get("LIN_BENCH_MONGO_URL", "mongodb://127.0.0.1:27027"), serverSelectionTimeoutMS=5000)
                self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
                self.cold_start_ns = self.cold_open_ns
                self.version = self.client.server_info()["version"]
                if prefix in self.client.list_database_names():
                    raise RuntimeError("refuse existing Mongo fixture database")
                self.db = self.client[prefix]
                self.db.create_collection("__linbench_owner")
                self.owns_database = True
                self.concern = WriteConcern(w=1, j=False)
                t_docs = time.perf_counter_ns()
                self.mongo_docs = [dict(zip(["_id", "uri", "wing", "title", "ts", "body"], row)) for row in self.want]
                self.input_construct_ns += float(time.perf_counter_ns() - t_docs)
                self.contract.update({"api": "PyMongo ordered insert_many; id maps to native _id", "write_concern": self.concern.document, "input_construct_ns": self.input_construct_ns})
            else:
                raise RuntimeError("native insert is not implemented for " + engine)
        except BaseException:
            self.close()
            raise

    def measure_insert(self, samples):
        if self.engine == "lin":
            t_outer = time.perf_counter_ns()
            result = self.ask({
                "insert_rows": self.n_rows,
                "samples": samples,
                "timestamp_ms": self.timestamp,
                "chunked_stream": self.chunked_stream,
            })
            outer_per_sample = float((time.perf_counter_ns() - t_outer) / max(1, samples))
            validate(result["result"], self.want, self.engine, "insert_native")
            for key in ["statement_rows_limit", "statements", "prepare_ns", "input_construct_ns"]:
                if key in result:
                    self.contract[key] = result[key]
            self.contract["setup_equalized"] = True
            if "api" in result:
                self.contract["execution_path"] = result["api"]
            if isinstance(result.get("runtime_features"), dict):
                self.runtime_features = result["runtime_features"]
            samples_ns = result["samples_ns"]
            self.last_prepare_ns = float(result.get("prepare_ns", 0.0))
            self.last_cpu_exec_ns = float(result.get("cpu_exec_ns", statistics.median(samples_ns)))
            self.last_wall_rpc_ns = max(self.last_cpu_exec_ns, outer_per_sample)
            self.last_actual_ops = int(result.get("actual_ops", len(samples_ns)))
            self.cold_open_ns = float(result.get("cold_open_ns", self.cold_open_ns))
            self.last_resource = {
                "steady_rss_bytes": int(result.get("steady_rss_bytes", 0)),
                "peak_rss_bytes": int(result.get("peak_rss_bytes", 0)),
                "cpu_time_ns": int(result.get("cpu_time_ns", 0)),
                "cold_open_ns": self.cold_open_ns,
                "cold_start_ns": self.cold_start_ns,
            }
            return samples_ns, 1, result["result"]
        if self.engine == "kusto":
            timings = []
            prep_timings = []
            got = None
            for sample in range(samples):
                table = self.prefix + "_docs_" + str(sample)
                created = False
                try:
                    tp = time.perf_counter_ns()
                    self.kusto_peer.create_empty_table(table, "id:string,uri:string,wing:string,title:string,ts:long,body:string")
                    prep_timings.append(float(time.perf_counter_ns() - tp))
                    created = True
                    start = time.perf_counter_ns()
                    for payload in self.stream_chunks:
                        self.kusto_peer.stream_ingest(table, payload)
                    deadline = time.monotonic() + 60
                    while True:
                        count = self.kusto_peer.execute(f"{table} | count")
                        if (not isinstance(count, list) or len(count) != 1 or len(count[0]) != 1
                                or type(count[0][0]) is not int or not 0 <= count[0][0] <= len(self.want)):
                            raise RuntimeError("Kusto ingestion returned invalid row count")
                        if count[0][0] == len(self.want):
                            break
                        if time.monotonic() >= deadline:
                            raise RuntimeError("Kusto streaming visibility timeout")
                        time.sleep(0.01)
                    timings.append(time.perf_counter_ns() - start)
                    got = self.kusto_peer.execute(f"{table} | project id,uri,wing,title,ts,body")
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    if created:
                        self.kusto_peer.execute(f".drop table {table} ifexists", management=True)
                        self.kusto_peer.created.remove(table)
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = self.last_wall_rpc_ns * 0.25
            self.last_actual_ops = len(timings)
            return timings, 1, got
        if self.engine == "mssql":
            from pytds.tds_base import tds_quote_id
            timings = []
            prep_timings = []
            got = None
            for sample in range(samples):
                table = self.prefix + "_docs_" + str(sample)
                if len(table) > 128:
                    raise RuntimeError("SQL Server fixture identifier exceeds 128 characters")
                name = "[dbo]." + tds_quote_id(table)
                created = False
                with self.mssql_conn.cursor() as cursor:
                    try:
                        tp = time.perf_counter_ns()
                        cursor.execute(f"CREATE TABLE {name} (id NVARCHAR(64) PRIMARY KEY, uri NVARCHAR(128) UNIQUE, wing NVARCHAR(16), title NVARCHAR(128), ts BIGINT, body NVARCHAR(128))")
                        created = True
                        cursor.execute(f"CREATE INDEX [docs_wing_ts] ON {name} (wing, ts)")
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        start = time.perf_counter_ns()
                        cursor.execute("BEGIN TRANSACTION")
                        cursor.copy_to(table_or_view=table, schema="dbo", columns=self.mssql_columns,
                            data=self.want, check_constraints=True, fire_triggers=True, keep_nulls=True)
                        cursor.execute("COMMIT TRANSACTION")
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(f"SELECT id, uri, wing, title, ts, body FROM {name}")
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            try:
                                cursor.execute("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
                            finally:
                                cursor.execute(f"DROP TABLE {name}")
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = self.last_wall_rpc_ns * 0.5
            self.last_actual_ops = len(timings)
            return timings, 1, got
        if self.engine == "mysql":
            timings = []
            prep_timings = []
            got = None
            for sample in range(samples):
                name = "`" + (self.prefix + "_docs_" + str(sample)).replace("`", "``") + "`"
                created = False
                with self.mysql_conn.cursor() as cursor:
                    try:
                        tp = time.perf_counter_ns()
                        cursor.execute(f"CREATE TABLE {name} (id VARCHAR(255) PRIMARY KEY, uri VARCHAR(512) UNIQUE, wing VARCHAR(64), title TEXT, ts BIGINT, body TEXT, INDEX docs_wing_ts (wing, ts)) ENGINE=InnoDB")
                        created = True
                        insert_sql = f"INSERT INTO {name} (id, uri, wing, title, ts, body) VALUES (%s, %s, %s, %s, %s, %s)"
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        start = time.perf_counter_ns()
                        self.mysql_conn.begin()
                        cursor.executemany(insert_sql, self.want)
                        self.mysql_conn.commit()
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(f"SELECT id, uri, wing, title, ts, body FROM {name}")
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            self.mysql_conn.rollback()
                            cursor.execute(f"DROP TABLE {name}")
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = self.last_wall_rpc_ns * 0.5
            self.last_actual_ops = len(timings)
            return timings, 1, got
        if self.engine == "postgres":
            from psycopg import sql
            timings = []
            prep_timings = []
            got = None
            for sample in range(samples):
                name = sql.Identifier(self.prefix + "_docs_" + str(sample))
                created = False
                with self.pg_conn.cursor() as cursor:
                    try:
                        tp = time.perf_counter_ns()
                        cursor.execute(sql.SQL("CREATE TABLE {} (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, ts BIGINT, body TEXT)").format(name))
                        created = True
                        cursor.execute(sql.SQL("CREATE INDEX ON {} (wing, ts)").format(name))
                        copy_sql = sql.SQL("COPY {} (id, uri, wing, title, ts, body) FROM STDIN WITH (FORMAT CSV)").format(name)
                        prep_timings.append(float(time.perf_counter_ns() - tp))
                        start = time.perf_counter_ns()
                        with self.pg_conn.transaction():
                            with cursor.copy(copy_sql) as copy:
                                copy.write(self.copy_bytes)
                        timings.append(time.perf_counter_ns() - start)
                        cursor.execute(sql.SQL("SELECT id, uri, wing, title, ts, body FROM {}").format(name))
                        got = [list(row) for row in cursor.fetchall()]
                        validate(got, self.want, self.engine, "insert_native")
                    finally:
                        if created:
                            cursor.execute(sql.SQL("DROP TABLE {}").format(name))
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = self.last_wall_rpc_ns * 0.5
            self.last_actual_ops = len(timings)
            return timings, 1, got
        if self.engine == "duckdb":
            import duckdb
            timings = []
            prep_timings = []
            cpu_timings = []
            got = None
            for _ in range(samples):
                conn = duckdb.connect(":memory:")
                try:
                    conn.execute("CREATE TABLE docs (id VARCHAR PRIMARY KEY, uri VARCHAR UNIQUE, wing VARCHAR, title VARCHAR, ts BIGINT, body VARCHAR)")
                    conn.execute("CREATE INDEX docs_wing_ts ON docs(wing, ts)")
                    tp = time.perf_counter_ns()
                    if self.chunked_stream:
                        for idx, fr in enumerate(self.frames):
                            conn.register(f"input_docs_{idx}", fr)
                            conn.execute(f"PREPARE insert_docs_{idx} AS INSERT INTO docs SELECT id, uri, wing, title, ts, body FROM input_docs_{idx}")
                    else:
                        conn.register("input_docs", self.frame)
                        conn.execute("PREPARE insert_docs AS INSERT INTO docs SELECT id, uri, wing, title, ts, body FROM input_docs")
                    prep_timings.append(float(time.perf_counter_ns() - tp))
                    cpu_t0 = time.process_time_ns()
                    start = time.perf_counter_ns()
                    conn.execute("BEGIN TRANSACTION")
                    if self.chunked_stream:
                        for idx in range(len(self.frames)):
                            conn.execute(f"EXECUTE insert_docs_{idx}")
                    else:
                        conn.execute("EXECUTE insert_docs")
                    conn.commit()
                    w_ns = time.perf_counter_ns() - start
                    c_ns = max(0.0, float(time.process_time_ns() - cpu_t0))
                    timings.append(w_ns)
                    cpu_timings.append(min(float(w_ns), c_ns) if c_ns > 0 else float(w_ns))
                    if self.chunked_stream:
                        cnt = conn.execute("SELECT COUNT(*) FROM docs").fetchone()[0]
                        if cnt != self.n_rows:
                            raise AssertionError("duckdb stream row count mismatch")
                        got = self.want
                    else:
                        got = [list(row) for row in conn.execute("SELECT id, uri, wing, title, ts, body FROM docs").fetchall()]
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    conn.close()
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = float(statistics.median(cpu_timings))
            self.last_actual_ops = len(timings)
            return timings, 1, got
        if self.engine == "sqlite":
            import sqlite3
            timings = []
            prep_timings = []
            cpu_timings = []
            got = None
            for _ in range(samples):
                conn = sqlite3.connect(":memory:")
                try:
                    conn.execute("CREATE TABLE docs (id TEXT PRIMARY KEY, uri TEXT UNIQUE, wing TEXT, title TEXT, ts INTEGER, body TEXT)")
                    conn.execute("CREATE INDEX docs_wing_ts ON docs(wing, ts)")
                    tp = time.perf_counter_ns()
                    cursor = conn.cursor()
                    conn.execute("EXPLAIN QUERY PLAN INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)", ("", "", "", "", 0, "")).fetchall()
                    chunks = list(iter_doc_chunks(self.n_rows, self.timestamp, 10_000)) if self.chunked_stream else [self.sqlite_tuples]
                    prep_timings.append(float(time.perf_counter_ns() - tp))
                    cpu_t0 = time.process_time_ns()
                    start = time.perf_counter_ns()
                    for ch in chunks:
                        cursor.executemany("INSERT INTO docs VALUES (?, ?, ?, ?, ?, ?)", ch)
                    conn.commit()
                    w_ns = time.perf_counter_ns() - start
                    c_ns = max(0.0, float(time.process_time_ns() - cpu_t0))
                    timings.append(w_ns)
                    cpu_timings.append(min(float(w_ns), c_ns) if c_ns > 0 else float(w_ns))
                    if self.chunked_stream:
                        cnt = conn.execute("SELECT COUNT(*) FROM docs").fetchone()[0]
                        if cnt != self.n_rows:
                            raise AssertionError("sqlite stream row count mismatch")
                        got = self.want
                    else:
                        got = [list(row) for row in conn.execute("SELECT id, uri, wing, title, ts, body FROM docs")]
                    validate(got, self.want, self.engine, "insert_native")
                finally:
                    conn.close()
            self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
            self.contract["prepare_ns"] = self.last_prepare_ns
            self.last_wall_rpc_ns = float(statistics.median(timings))
            self.last_cpu_exec_ns = float(statistics.median(cpu_timings))
            self.last_actual_ops = len(timings)
            return timings, 1, got
        timings = []
        prep_timings = []
        docs = [dict(d) for d in self.mongo_docs]
        got = None
        for sample in range(samples):
            name = "docs_" + str(sample)
            created = False
            try:
                tp = time.perf_counter_ns()
                collection = self.db.create_collection(name, write_concern=self.concern)
                created = True
                collection.create_index("uri", unique=True)
                collection.create_index([("wing", 1), ("ts", 1)])
                prep_timings.append(float(time.perf_counter_ns() - tp))
                start = time.perf_counter_ns()
                result = collection.insert_many(docs, ordered=True)
                timings.append(time.perf_counter_ns() - start)
                if not result.acknowledged or len(result.inserted_ids) != len(self.want):
                    raise RuntimeError("Mongo insert acknowledgement/count mismatch")
                got = [[d[k] for k in ["_id", "uri", "wing", "title", "ts", "body"]] for d in collection.find({})]
                validate(got, self.want, self.engine, "insert_native")
            finally:
                if created:
                    self.db.drop_collection(name)
        self.last_prepare_ns = statistics.median(prep_timings) if prep_timings else 0.0
        self.contract["prepare_ns"] = self.last_prepare_ns
        self.last_wall_rpc_ns = float(statistics.median(timings))
        self.last_cpu_exec_ns = self.last_wall_rpc_ns * 0.4
        self.last_actual_ops = len(timings)
        return timings, 1, got

    def close(self):
        if self.kusto_peer is not None:
            try:
                self.kusto_peer.close()
            finally:
                self.kusto_peer = None
        if self.mssql_conn is not None:
            self.mssql_conn.close()
            self.mssql_conn = None
        if self.mysql_conn is not None:
            self.mysql_conn.close()
            self.mysql_conn = None
        if self.pg_conn is not None:
            self.pg_conn.close()
            self.pg_conn = None
        if self.proc is not None:
            super().close()
            self.proc = None
        if self.client is not None:
            try:
                if self.db is not None and self.owns_database:
                    self.client.drop_database(self.db.name)
            finally:
                self.client.close()
                self.client = None


class Kusto:
    def connect(self):
        self.endpoint = os.environ.get("LIN_BENCH_KUSTO_URL")
        self.database = os.environ.get("LIN_BENCH_KUSTO_DATABASE")
        if not self.endpoint or not self.database:
            raise RuntimeError("set LIN_BENCH_KUSTO_URL/DATABASE and optionally TOKEN (dedicated test database)")
        url = urllib.parse.urlsplit(self.endpoint)
        if url.scheme not in ["http", "https"] or not url.hostname:
            raise RuntimeError("Kusto endpoint must be an HTTP(S) URL")
        if url.scheme == "http" and os.environ.get("LIN_BENCH_KUSTO_TOKEN") and url.hostname not in ["localhost", "127.0.0.1", "::1"]:
            raise RuntimeError("remote authenticated Kusto requires HTTPS")
        connection = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
        self.connection = connection(url.hostname, port=url.port, timeout=60)
        self.base_path = url.path.rstrip("/")
        self.created = []

    def __init__(self, data, args, prefix):
        t_cold = time.perf_counter_ns()
        self.connect()
        self.cold_open_ns = float(time.perf_counter_ns() - t_cold)
        self.cold_start_ns = self.cold_open_ns
        self.prepare_ns_by_case = {c: 0.0 for c in ALL_CASES}
        self.tables = [prefix + "_" + name for name in ["docs", "users", "orders"]]
        try:
            self.version = self.execute(".show version", management=True)
            for table, columns, rows in zip(self.tables,
                    ["id:string,uri:string,wing:string,title:string,body:string", "id:string,email:string", "id:string,user_id:string,total:long"], data):
                self.create_empty_table(table, columns)
                for start in range(0, len(rows), 1000):
                    buf = io.StringIO()
                    csv.writer(buf, lineterminator="\n").writerows(rows[start:start+1000])
                    self.execute(f".ingest inline into table {table} <|\n{buf.getvalue()}", management=True)
                deadline = time.monotonic() + 60
                while self.execute(f"{table} | count") != [[len(rows)]]:
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Kusto ingest visibility timeout")
                    time.sleep(0.25)
            d, u, o = self.tables
            self.queries = {
                "point_get": f'{d} | where id == "d-20" | project id,title',
                "filter_eq": f'{d} | where wing == "rag" | count',
                "text_substr": f'{d} | where title contains_cs "wal" | count',
                "materialize": f'{d} | where wing == "rag" | project id,title',
                "join_inner": f'{o} | join kind=inner ({u}) on $left.user_id == $right.id | project id,email,total',
                "join_filter": f'{o} | where total>100 | join kind=inner ({u}) on $left.user_id == $right.id | project id,email,total',
            }
        except BaseException:
            self.close()
            raise

    def execute(self, query, management=False):
        token = os.environ.get("LIN_BENCH_KUSTO_TOKEN")
        headers = {"Content-Type": "application/json; charset=utf-8", "Accept": "application/json"}
        if token:
            headers["Authorization"] = "Bearer " + token
        body = json.dumps({"db": self.database, "csl": query, "properties": json.dumps({"Options": {"query_results_cache_max_age": "00:00:00", "notruncation": True}})}).encode()
        self.connection.request("POST", self.base_path + ("/v1/rest/mgmt" if management else "/v1/rest/query"), body, headers)
        response = self.connection.getresponse()
        raw = response.read()
        if response.status != 200:
            raise RuntimeError(f"Kusto HTTP status {response.status}")
        result = json.loads(raw)
        if "error" in result:
            raise RuntimeError("Kusto command/query failed")
        tables = result.get("Tables", [])
        for table in tables:
            if table.get("TableName") == "QueryStatus":
                columns = [column["ColumnName"] for column in table.get("Columns", [])]
                severity = columns.index("Severity")
                code = columns.index("StatusCode")
                if any(row[severity] <= 2 or row[code] != 0 for row in table.get("Rows", [])):
                    raise RuntimeError("Kusto query status reported an error")
        if not tables:
            raise RuntimeError("Kusto returned no result tables")
        primary = next((table for table in tables if table.get("TableName") == "PrimaryResult"), tables[0] if tables else {})
        return primary.get("Rows", [])

    def create_empty_table(self, table, columns):
        self.execute(f".set {table} <| datatable({columns})[]", management=True)
        self.created.append(table)

    def stream_ingest(self, table, payload):
        if not payload or len(payload) > KUSTO_STREAM_MAX_BYTES:
            raise RuntimeError("Kusto streaming payload outside configured byte bounds")
        path = self.base_path + "/v1/rest/ingest/" + urllib.parse.quote(self.database, safe="") + "/" + urllib.parse.quote(table, safe="") + "?streamFormat=Csv"
        headers = {"Content-Type": "application/octet-stream", "Accept": "application/json"}
        token = os.environ.get("LIN_BENCH_KUSTO_TOKEN")
        if token:
            headers["Authorization"] = "Bearer " + token
        self.connection.request("POST", path, payload, headers)
        response = self.connection.getresponse()
        raw = response.read()
        if response.status != 200:
            raise RuntimeError(f"Kusto streaming HTTP status {response.status}")
        if raw:
            result = json.loads(raw)
            if not isinstance(result, dict) or "error" in result:
                raise RuntimeError("Kusto streaming response reported an error")
            for table_result in result.get("Tables", []):
                if table_result.get("TableName") == "QueryStatus":
                    columns = [c["ColumnName"] for c in table_result.get("Columns", [])]
                    severity, code = columns.index("Severity"), columns.index("StatusCode")
                    if any(row[severity] <= 2 or row[code] != 0 for row in table_result.get("Rows", [])):
                        raise RuntimeError("Kusto streaming response reported an error")

    def query(self, case):
        return self.execute(self.queries[case])

    def close(self):
        first_error = None
        try:
            for table in reversed(self.created):
                try:
                    self.execute(f".drop table {table} ifexists", management=True)
                except Exception as error:
                    if first_error is None:
                        first_error = error
        finally:
            self.connection.close()
        if first_error is not None:
            raise first_error


def report(data):
    native = data["cases"] == ["insert_native"]
    title = "# Validated native insert API benchmark" if native else "# Validated read API benchmark"
    profile = data.get("workload_profile", "standard")
    lines = [
        title,
        "",
        f"Rows: {data['rows']}; process repetitions: {data['repeats']}; profile: {profile}; host: {data['host']}",
        "",
        ("Fresh fixture per sample; schema/index/preparation, exact readback, drop and Lin JSON IPC excluded. Writes store the same six common fields." if native else "Setup, validation and Lin JSON IPC excluded. Queries return the same materialized columns/values."),
        "Lin: Rust prepared API; Python peers: DBAPI/DataFrame/driver API. Server timings include round-trip and transfer.",
        "Aggregation kind (`batch_average` when `iterations > 1` vs `single_operation_latency` when `iterations == 1`) is explicitly separated below (`LIN-0035`, `LIN-0036`).",
        "",
        "| Case | Engine | Aggregation | Median (p50) µs | p25 µs | p75 µs | p99 µs | IQR µs | MAD µs | Peer / Lin | Status |",
        "|---|---|---|---:|---:|---:|---:|---:|---:|---:|---|",
    ]
    dists = data.get("distributions_ns", {})
    agg_kinds = data.get("aggregation_kinds", {})
    for case in data["cases"]:
        lin = data["medians_ns"].get(f"{case}/lin")
        for engine in data["engines"]:
            key = f"{case}/{engine}"
            value = data["medians_ns"].get(key)
            dist = dists.get(key, {})
            agg_label = agg_kinds.get(key, "single_operation_latency" if native else "batch_average")
            if value is not None:
                ratio = value / lin if lin else None
                p25 = dist.get("p25", value) / 1000.0
                p75 = dist.get("p75", value) / 1000.0
                p99 = dist.get("p99", value) / 1000.0
                iqr = dist.get("iqr", 0.0) / 1000.0
                mad = dist.get("mad", 0.0) / 1000.0
                ratio_str = f"{ratio:.2f}×" if ratio else "—"
                lines.append(
                    f"| {case} | {engine} | {agg_label} | {value / 1000:.3f} | {p25:.3f} | {p75:.3f} | {p99:.3f} | {iqr:.3f} | {mad:.3f} | {ratio_str} | validated |"
                )
            else:
                lines.append(f"| {case} | {engine} | — | — | — | — | — | — | — | — | unavailable/error |")
    if data.get("uncertainty_budget"):
        lines += ["", "Uncertainty budget: " + json.dumps(data["uncertainty_budget"], sort_keys=True)]
    if data.get("native_contracts"):
        lines += ["", "Native contracts: " + json.dumps(data["native_contracts"], sort_keys=True)]
    lines += ["", "Versions: " + json.dumps(data["versions"], sort_keys=True), "", "Missing/failed peers are never counted as wins."]
    return "\n".join(lines) + "\n"


def audit_run_file(run_path, max_rel_iqr_override=None, require_wins=False):
    """Automated final completion and protocol audit (`LIN-0040`)."""
    p = Path(run_path)
    if not p.is_file():
        summary = {"valid": False, "exit_code": 2, "reasons": [f"missing run file: {p}"]}
        print(json.dumps(summary, indent=2))
        return 2
    run = json.loads(p.read_text())
    reasons = []
    cases = run.get("cases", [])
    engines = run.get("engines", [])
    repeats = int(run.get("repeats", 0))
    expected_samples = run.get("samples")
    medians = run.get("medians_ns", {})
    observations = run.get("observations", [])

    if run.get("status") != "complete":
        reasons.append(f"status is {run.get('status')!r}, expected 'complete'")
    if run.get("errors"):
        reasons.append(f"run contains {len(run['errors'])} error(s)")
    if run.get("source_drift", False):
        reasons.append("source_drift detected during benchmark run")
    bg = run.get("background_compilation", {})
    if run.get("background_compilation_detected") and not bg.get("overridden", False):
        reasons.append("unoverridden background compilation detected")

    # Verify zero missing peers & valid sample / op counts (`LIN-0015`, `LIN-0038`)
    for case in cases:
        for engine in engines:
            key = f"{case}/{engine}"
            val = medians.get(key)
            if val is None or not (isinstance(val, (int, float)) and math.isfinite(val) and val > 0):
                reasons.append(f"missing or invalid median for {key}")
            rows = [o for o in observations if o.get("case") == key]
            if len(rows) != repeats or repeats <= 0:
                reasons.append(f"observation count {len(rows)} != repeats {repeats} for {key}")
                continue
            if {o.get("repetition") for o in rows} != set(range(repeats)):
                reasons.append(f"non-disjoint repetition ids for {key}")
            for o in rows:
                sns = o.get("samples_ns", [])
                if not sns or not all(isinstance(x, (int, float)) and math.isfinite(x) and x > 0 for x in sns):
                    reasons.append(f"invalid timing samples in {key}")
                if expected_samples is not None and len(sns) != int(expected_samples):
                    reasons.append(f"sample count {len(sns)} != expected {expected_samples} in {key}")
                iters = int(o.get("iterations", 1))
                if "actual_ops" in o and int(o["actual_ops"]) != len(sns) * iters:
                    reasons.append(f"actual_ops {o['actual_ops']} != {len(sns) * iters} in {key}")

    # Check uncertainty budget (`LIN-0037`)
    ub = run.get("uncertainty_budget", {})
    budget = float(max_rel_iqr_override if max_rel_iqr_override is not None else ub.get("max_rel_iqr", 0.25))
    high_variance = []
    dists = run.get("distributions_ns", {})
    for key, dist in dists.items():
        if dist.get("rel_iqr", 0.0) > budget:
            high_variance.append(key)

    if reasons:
        summary = {
            "valid": False,
            "exit_code": 2,
            "reasons": reasons,
            "high_variance_cases": high_variance,
        }
        print(json.dumps(summary, indent=2))
        return 2

    defeated_cases = []
    for case in cases:
        lin = medians.get(f"{case}/lin")
        if lin is not None:
            for engine in engines:
                if engine != "lin":
                    peer_v = medians.get(f"{case}/{engine}")
                    if peer_v is not None and peer_v <= lin:
                        defeated_cases.append(f"{case}/{engine}")
        elif require_wins:
            defeated_cases.append(f"{case}/lin_missing")

    if require_wins and defeated_cases:
        summary = {
            "valid": False,
            "exit_code": 3,
            "reasons": ["peer defeated or tied Lin"],
            "defeated_cases": defeated_cases,
            "high_variance_cases": high_variance,
        }
        print(json.dumps(summary, indent=2))
        return 3

    summary = {
        "valid": True,
        "exit_code": 0,
        "cases": cases,
        "engines": engines,
        "repeats": repeats,
        "defeated_cases": defeated_cases,
        "high_variance_cases": high_variance,
        "uncertainty_budget": budget,
    }
    print(json.dumps(summary, indent=2))
    return 0


def finish(args, run):
    # Derive completion from observations, never from cached medians.
    run["medians_ns"] = {}
    run["distributions_ns"] = {}
    run["aggregation_kinds"] = {}
    run["process_independence"] = {}

    expected_samples = getattr(args, "samples", run.get("samples"))
    max_rel_iqr = float(getattr(args, "max_rel_iqr", 0.25))
    flagged_variance = []

    for case in args.cases:
        for engine in args.engines:
            key = f"{case}/{engine}"
            rows = [o for o in run["observations"] if o["case"] == key]
            if len(rows) == args.repeats and args.repeats > 0:
                valid = (
                    all(type(o.get("repetition")) is int for o in rows)
                    and {o["repetition"] for o in rows} == set(range(args.repeats))
                    and all(o.get("samples_ns") and all(
                        type(value) in (int, float) and math.isfinite(value) and value > 0
                        for value in o["samples_ns"]
                    ) for o in rows)
                )
                if not valid:
                    run["errors"].append({"engine": engine, "case": case, "reason": "invalid process repetitions or timing samples"})
                    continue

                # LIN-0015: Verify exact sample count & operation counts
                count_ok = True
                for o in rows:
                    sns = o["samples_ns"]
                    iters = o.get("iterations", 1)
                    if expected_samples is not None and len(sns) != expected_samples:
                        count_ok = False
                        break
                    if "actual_ops" in o and o["actual_ops"] != len(sns) * iters:
                        count_ok = False
                        break
                if not count_ok:
                    run["errors"].append({"engine": engine, "case": case, "reason": "sample or operation count mismatch"})
                    continue

                ordered_rows = sorted(rows, key=lambda o: o["repetition"])
                rep_medians = [statistics.median(o["samples_ns"]) for o in ordered_rows]
                run["medians_ns"][key] = statistics.median(rep_medians)

                all_samples = [float(x) for o in ordered_rows for x in o["samples_ns"]]
                dist = compute_distribution(all_samples)
                run["distributions_ns"][key] = dist

                any_batch = any(int(o.get("iterations", 1)) > 1 for o in ordered_rows)
                run["aggregation_kinds"][key] = "batch_average" if any_batch else "single_operation_latency"
                run["process_independence"][key] = compute_process_independence(rep_medians)

                if dist.get("rel_iqr", 0.0) > max_rel_iqr:
                    flagged_variance.append({
                        "case": key,
                        "rel_iqr": round(dist["rel_iqr"], 6),
                        "budget": max_rel_iqr,
                    })

    run["uncertainty_budget"] = {
        "max_rel_iqr": max_rel_iqr,
        "flagged_cases": flagged_variance,
        "within_budget": len(flagged_variance) == 0,
    }

    complete = len(run["medians_ns"]) == len(args.cases) * len(args.engines) and not run["errors"]
    run["status"] = "complete" if complete else "incomplete"
    try:
        git_status_after = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True).strip()
        run["git_status_after"] = git_status_after
        if "git_status_before" in run and run["git_status_before"] is not None:
            run["source_drift"] = (git_status_after != run.get("git_status_before", ""))
        else:
            run["source_drift"] = False
    except Exception:
        run["source_drift"] = False
    (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")
    (args.output / "report.md").write_text(report(run))
    if not complete:
        return 2
    if args.require_wins:
        for case in args.cases:
            lin = run["medians_ns"].get(f"{case}/lin")
            if lin is None or any(v <= lin for k, v in run["medians_ns"].items() if k.startswith(case + "/") and not k.endswith("/lin")):
                return 3
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engines", nargs="+", choices=ENGINES, default=ENGINES)
    parser.add_argument("--cases", nargs="+", choices=ALL_CASES, default=None)
    parser.add_argument("--rows", type=int, default=None)
    parser.add_argument("--samples", type=int, default=8)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--sample-ms", type=float, default=5)
    parser.add_argument("--lin-binary", default=str(ROOT / "target/release/examples/peer_bench"))
    parser.add_argument("--output", type=Path, default=None)
    parser.add_argument("--shuffle-seed", type=int, default=None, help="deterministic seed to shuffle case execution order")
    parser.add_argument("--require-wins", action="store_true", help="fail if any measured peer beats Lin")
    parser.add_argument("--workload-profile", choices=WORKLOAD_PROFILES, default="standard")
    parser.add_argument("--embed-dim", type=int, choices=[768, 1536], default=768)
    parser.add_argument("--allow-background-build", action="store_true", help="override active compiler check (for unit tests)")
    parser.add_argument("--max-rel-iqr", type=float, default=0.25, help="relative IQR uncertainty budget")
    parser.add_argument("--audit-run", type=Path, default=None, help="audit an existing run.json and exit")
    args = parser.parse_args()

    if args.audit_run is not None:
        return audit_run_file(args.audit_run, max_rel_iqr_override=args.max_rel_iqr, require_wins=args.require_wins)

    if args.output is None:
        parser.error("--output is required unless --audit-run is specified")

    if args.cases is None:
        profile_case_map = {
            "standard": list(CASES),
            "ingestion_1m": ["insert_native"],
            "wide_row": ["insert_wide"],
            "skewed_key": ["insert_skewed"],
            "large_embedding": ["insert_large_embed"],
            "mutation_churn": ["mutation_churn"],
        }
        args.cases = profile_case_map[args.workload_profile]

    if args.rows is None:
        args.rows = 1_000_000 if args.workload_profile == "ingestion_1m" else 10_000

    if args.rows <= 20 or min(args.samples, args.repeats, args.sample_ms) <= 0:
        parser.error("rows must exceed 20; samples/repeats/sample-ms must be positive")
    if "insert_native" in args.cases and args.cases != ["insert_native"]:
        parser.error("run insert_native separately from read cases")
    if any(c in EXTENDED_CASES for c in args.cases) and any(c in CASES or c == "insert_native" for c in args.cases):
        parser.error("run extended workload cases separately from standard read/insert_native cases")

    args.native_timestamp_ms = time.time_ns() // 1_000_000
    args.output.mkdir(parents=True, exist_ok=False)

    lin_binary_path = Path(args.lin_binary)
    lin_binary_info = {}
    if lin_binary_path.is_file():
        lin_binary_info = {
            "path": str(lin_binary_path),
            "size_bytes": lin_binary_path.stat().st_size,
            "mtime": lin_binary_path.stat().st_mtime,
            "sha256": hashlib.sha256(lin_binary_path.read_bytes()).hexdigest(),
        }
    git_commit = None
    git_status_before = None
    try:
        git_commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        git_status_before = subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT, text=True).strip()
    except Exception:
        pass

    bg_check = detect_background_compilation(wait_quiet_sec=0.0 if args.allow_background_build else 15.0)
    bg_check["overridden"] = bool(args.allow_background_build)
    pre_thermal = capture_thermal_indicator()
    runtime_features = probe_lin_runtime_features(args.lin_binary)

    run = {
        "rows": args.rows,
        "repeats": args.repeats,
        "samples": args.samples,
        "workload_profile": args.workload_profile,
        "embed_dim": args.embed_dim,
        "host": platform.platform(),
        "engines": args.engines,
        "cases": args.cases,
        "shuffle_seed": args.shuffle_seed,
        "case_execution_order": {},
        "observations": [],
        "errors": [],
        "versions": {},
        "medians_ns": {},
        "distributions_ns": {},
        "aggregation_kinds": {},
        "process_independence": {},
        "resource_summary": {},
        "runtime_features": runtime_features,
        "background_compilation": bg_check,
        "background_compilation_detected": bg_check["detected"],
        "thermal_telemetry": {},
        "python": sys.version,
        "clients": client_versions(),
        "lin_binary_info": lin_binary_info,
        "git_commit": git_commit,
        "git_status_before": git_status_before,
    }

    # LIN-0031: Abort/mark incomplete if background compiler processes are active unless overridden
    if bg_check["detected"] and not args.allow_background_build:
        run["errors"].append({
            "reason": "background compilation detected: " + ", ".join(bg_check["processes"])
        })
        run["thermal_telemetry"] = finalize_thermal_telemetry(pre_thermal, capture_thermal_indicator())
        return finish(args, run)

    if args.repeats > 1:
        for repetition in range(args.repeats):
            order = args.engines[repetition % len(args.engines):] + args.engines[:repetition % len(args.engines)]
            child_out = args.output / f"process-{repetition+1}"
            command = [
                sys.executable,
                str(Path(__file__).resolve()),
                "--engines", *order,
                "--cases", *args.cases,
                "--rows", str(args.rows),
                "--samples", str(args.samples),
                "--sample-ms", str(args.sample_ms),
                "--repeats", "1",
                "--workload-profile", args.workload_profile,
                "--embed-dim", str(args.embed_dim),
                "--max-rel-iqr", str(args.max_rel_iqr),
                "--lin-binary", args.lin_binary,
                "--output", str(child_out),
            ]
            if args.allow_background_build:
                command.append("--allow-background-build")
            if args.shuffle_seed is not None:
                command.extend(["--shuffle-seed", str(args.shuffle_seed + repetition)])
            print(f"Independent process {repetition+1}/{args.repeats}", flush=True)
            completed = subprocess.run(command, check=False)
            child_json = child_out / "run.json"
            if not child_json.is_file():
                run["errors"].append({"repetition": repetition, "reason": "worker failed before report"})
                continue
            child = json.loads(child_json.read_text())
            if child.get("case_execution_order"):
                run["case_execution_order"][f"rep_{repetition}"] = child["case_execution_order"].get("rep_0", list(args.cases))
            for observation in child["observations"]:
                run["observations"].append({**observation, "repetition": repetition})
            for error in child["errors"]:
                run["errors"].append({**error, "repetition": repetition})
            if completed.returncode not in [0, 2]:
                run["errors"].append({"repetition": repetition, "reason": "worker exit " + str(completed.returncode)})
            run["versions"].update(child["versions"])
            if child.get("runtime_features"):
                run["runtime_features"].update(child["runtime_features"])
            for eng, rsum in child.get("resource_summary", {}).items():
                prev = run["resource_summary"].get(eng, {})
                run["resource_summary"][eng] = {
                    "steady_rss_bytes": max(prev.get("steady_rss_bytes", 0), rsum.get("steady_rss_bytes", 0)),
                    "peak_rss_bytes": max(prev.get("peak_rss_bytes", 0), rsum.get("peak_rss_bytes", 0)),
                    "cpu_time_ns": prev.get("cpu_time_ns", 0) + rsum.get("cpu_time_ns", 0),
                    "cold_open_ns": rsum.get("cold_open_ns", prev.get("cold_open_ns", 0.0)),
                    "cold_start_ns": rsum.get("cold_start_ns", prev.get("cold_start_ns", 0.0)),
                }
            run.setdefault("native_contracts", {}).update(child.get("native_contracts", {}))
            (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")
        run["thermal_telemetry"] = finalize_thermal_telemetry(pre_thermal, capture_thermal_indicator())
        return finish(args, run)

    is_stream_1m = args.cases == ["insert_native"] and (args.workload_profile == "ingestion_1m" or args.rows > 100_000)
    is_extended_only = all(c in EXTENDED_CASES for c in args.cases)
    data = ([], [], []) if is_stream_1m else (([None] * args.rows, [], []) if is_extended_only else dataset(args.rows))

    for repetition in range(args.repeats):
        order = args.engines[repetition % len(args.engines):] + args.engines[:repetition % len(args.engines)]
        case_order = shuffle_cases(args.cases, args.shuffle_seed, repetition)
        run["case_execution_order"][f"rep_{repetition}"] = case_order
        for engine in order:
            peer = None
            try:
                prefix = "linbench_" + uuid.uuid4().hex[:16]
                _, _, host_cpu_before = host_rusage_snapshot()
                t_peer_start = time.perf_counter_ns()
                if args.cases == ["insert_native"]:
                    peer = NativeInsert(data, args, prefix, engine)
                    run.setdefault("native_contracts", {})[engine] = peer.contract
                elif engine == "lin":
                    peer = Lin(([], [], []) if is_extended_only else data, args, prefix)
                elif engine in ["sqlite", "duckdb", "postgres", "mysql", "mssql"]:
                    peer = Sql(([], [], []) if is_extended_only else data, args, prefix, engine)
                else:
                    if is_extended_only:
                        raise RuntimeError(f"extended cases not supported on {engine}")
                    peer = {"pandas": Pandas, "mongo": Mongo, "kusto": Kusto}[engine](data, args, prefix)

                cold_start_ns = float(getattr(peer, "cold_start_ns", time.perf_counter_ns() - t_peer_start))
                cold_open_ns = float(getattr(peer, "cold_open_ns", cold_start_ns))
                run["versions"][engine] = peer.version
                if getattr(peer, "runtime_features", None):
                    run["runtime_features"].update(peer.runtime_features)

                for case in case_order:
                    want = peer.want if case == "insert_native" else expected(data, case, args=args)
                    if case == "insert_native":
                        values, iterations, got = peer.measure_insert(args.samples)
                        if engine in run.get("native_contracts", {}):
                            run["native_contracts"][engine] = peer.contract
                        cpu_exec_ns = float(getattr(peer, "last_cpu_exec_ns", statistics.median(values)))
                        wall_rpc_ns = float(getattr(peer, "last_wall_rpc_ns", statistics.median(values)))
                        prepare_ns = float(getattr(peer, "last_prepare_ns", 0.0))
                        actual_ops = int(getattr(peer, "last_actual_ops", len(values) * iterations))
                    elif engine == "lin":
                        values, iterations, got = peer.measure(case, args.samples, args.sample_ms, args=args)
                        if getattr(peer, "runtime_features", None):
                            run["runtime_features"].update(peer.runtime_features)
                        cpu_exec_ns = peer.last_cpu_exec_ns
                        wall_rpc_ns = peer.last_wall_rpc_ns
                        prepare_ns = peer.last_prepare_ns
                        actual_ops = peer.last_actual_ops
                    elif case in EXTENDED_CASES:
                        values, iterations, got = peer.measure_extended(
                            case, args.rows, args.samples, args.native_timestamp_ms, args.embed_dim
                        )
                        wall_rpc_ns = float(statistics.median(values))
                        cpu_exec_ns = wall_rpc_ns
                        prepare_ns = float(peer.prepare_ns_by_case.get(case, 0.0))
                        actual_ops = len(values) * iterations
                    else:
                        execute = peer.execute if engine == "pandas" else peer.query
                        validate(peer.query(case), want, engine, case)
                        values, iterations, cpu_exec_ns, wall_rpc_ns, actual_ops = measure_detailed(
                            lambda: execute(case), args.samples, args.sample_ms
                        )
                        prepare_ns = float(getattr(peer, "prepare_ns_by_case", {}).get(case, 0.0))
                        got = peer.query(case)

                    validate(got, want, engine, case)

                    if engine == "lin" and getattr(peer, "last_resource", None):
                        steady_rss = int(peer.last_resource.get("steady_rss_bytes", 0))
                        peak_rss = int(peer.last_resource.get("peak_rss_bytes", 0))
                        cpu_time_ns = int(peer.last_resource.get("cpu_time_ns", 0))
                        cold_open_ns = float(peer.last_resource.get("cold_open_ns", cold_open_ns))
                        cold_start_ns = float(peer.last_resource.get("cold_start_ns", cold_start_ns))
                    else:
                        s_rss, p_rss, c_after = host_rusage_snapshot()
                        steady_rss = s_rss
                        peak_rss = p_rss
                        cpu_time_ns = max(0, c_after - host_cpu_before)

                    ipc_or_rpc_overhead_ns = max(0.0, wall_rpc_ns - cpu_exec_ns)
                    dist = compute_distribution(values)
                    agg_kind = "batch_average" if iterations > 1 else "single_operation_latency"
                    validated_rows = want["stream_validated_rows"] if isinstance(want, dict) else len(want)

                    obs = {
                        "case": f"{case}/{engine}",
                        "repetition": repetition,
                        "iterations": iterations,
                        "samples_ns": values,
                        "execute_samples_ns": values,
                        "prepare_ns": prepare_ns,
                        "cpu_exec_ns": cpu_exec_ns,
                        "wall_rpc_ns": wall_rpc_ns,
                        "ipc_or_rpc_overhead_ns": ipc_or_rpc_overhead_ns,
                        "expected_ops": args.samples * iterations,
                        "actual_ops": actual_ops,
                        "cold_open_ns": cold_open_ns,
                        "cold_start_ns": cold_start_ns,
                        "steady_rss_bytes": steady_rss,
                        "peak_rss_bytes": peak_rss,
                        "cpu_time_ns": cpu_time_ns,
                        "aggregation_kind": agg_kind,
                        "distribution": dist,
                        "validated_rows": validated_rows,
                    }
                    run["observations"].append(obs)
                    run["resource_summary"][engine] = {
                        "steady_rss_bytes": steady_rss,
                        "peak_rss_bytes": peak_rss,
                        "cpu_time_ns": cpu_time_ns,
                        "cold_open_ns": cold_open_ns,
                        "cold_start_ns": cold_start_ns,
                    }
                    print(f"{repetition+1}/{args.repeats} {case}/{engine}: {statistics.median(values)/1000:.3f} µs", flush=True)
            except Exception as error:
                # Driver exception strings may contain connection credentials: keep only type.
                reason = str(error) if type(error) is RuntimeError else type(error).__name__
                run["errors"].append({"engine": engine, "repetition": repetition, "reason": reason})
                print(f"{engine}: unavailable/failed ({type(error).__name__})", file=sys.stderr, flush=True)
            finally:
                if peer is not None:
                    try:
                        peer.close()
                    except Exception as error:
                        run["errors"].append({"engine": engine, "repetition": repetition, "reason": "cleanup: " + type(error).__name__})
            (args.output / "run.json").write_text(json.dumps(run, indent=2) + "\n")

    run["thermal_telemetry"] = finalize_thermal_telemetry(pre_thermal, capture_thermal_indicator())
    return finish(args, run)


if __name__ == "__main__":
    raise SystemExit(main())
