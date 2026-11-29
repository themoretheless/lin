//! End-to-end qualification suite for all 25 `D01` benchmark protocol items (`LIN-0009`..`LIN-0040`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bench_script() -> PathBuf {
    repo_root().join("scripts/bench-peers.py")
}

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("lin_d01_qual_{tag}_{}_{}", std::process::id(), nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn worker_binary() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let root = repo_root();
        let target_dir = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("target"));
        let is_release = !cfg!(debug_assertions);
        let preferred = if is_release {
            [
                target_dir.join("release/examples/peer_bench"),
                target_dir.join("release/lin-peer-worker"),
                target_dir.join("debug/examples/peer_bench"),
            ]
        } else {
            [
                target_dir.join("debug/examples/peer_bench"),
                target_dir.join("debug/lin-peer-worker"),
                target_dir.join("release/examples/peer_bench"),
            ]
        };
        for cand in &preferred {
            if cand.is_file() {
                return cand.clone();
            }
        }
        // Build `lin-peer-worker` in an isolated target subdir so nested `cargo` never
        // contends on outer `cargo test`'s target-dir lock or dev-dependencies.
        let helper_target = target_dir.join("peer_worker_test_target");
        let mut cmd = Command::new("cargo");
        cmd.current_dir(&root)
            .args(["build", "-p", "lin-peer-worker"])
            .env("CARGO_TARGET_DIR", &helper_target);
        if is_release {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("cargo build -p lin-peer-worker");
        assert!(status.success(), "building lin-peer-worker failed");
        let profile_dir = if is_release { "release" } else { "debug" };
        let bin = helper_target.join(format!("{profile_dir}/lin-peer-worker"));
        assert!(bin.is_file(), "expected worker binary at {}", bin.display());
        bin
    })
}

fn python_exe() -> &'static str {
    static PY: OnceLock<String> = OnceLock::new();
    PY.get_or_init(|| {
        let candidates = [
            repo_root().join(".venv/bin/python3"),
            PathBuf::from("/Users/themoretheless/Documents/Sources/lin/.venv/bin/python3"),
        ];
        for cand in candidates {
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
        "python3".to_string()
    })
}

fn has_python_module(module: &str) -> bool {
    Command::new(python_exe())
        .args(["-c", &format!("import {module}")])
        .stderr(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn existing_python_contract_suite_stays_green() {
    let py = python_exe();
    let out = if has_python_module("duckdb") && has_python_module("pytds") {
        Command::new(py)
            .current_dir(repo_root())
            .env("_LIN_BENCH_FAKE_PS_OUTPUT", "zsh\npython3\n")
            .arg("scripts/test-bench-peers.py")
            .output()
            .unwrap()
    } else {
        // Run all stdlib-compatible contract tests when optional drivers aren't in system python3
        Command::new(py)
            .current_dir(repo_root())
            .env("_LIN_BENCH_FAKE_PS_OUTPUT", "zsh\npython3\n")
            .args([
                "-c",
                r#"import importlib.util, unittest
from pathlib import Path
spec = importlib.util.spec_from_file_location("tbp", Path("scripts/test-bench-peers.py"))
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
suite = unittest.TestSuite()
for name in dir(mod.BenchmarkContractTests):
    if name.startswith("test_") and "duckdb" not in name and "mssql" not in name:
        suite.addTest(mod.BenchmarkContractTests(name))
res = unittest.TextTestRunner(verbosity=2).run(suite)
raise SystemExit(0 if res.wasSuccessful() else 1)
"#,
            ])
            .output()
            .unwrap()
    };
    assert!(
        out.status.success(),
        "test-bench-peers.py failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn d01_read_splits_distributions_independence_resources_and_audit() {
    let tmp = unique_temp_dir("read_matrix");
    let run_dir = tmp.join("run");
    let bin = worker_binary();

    let out = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args([
            "--engines",
            "lin",
            "sqlite",
            "--cases",
            "point_get",
            "filter_eq",
            "--rows",
            "60",
            "--samples",
            "4",
            "--repeats",
            "3",
            "--sample-ms",
            "0.2",
            "--shuffle-seed",
            "42",
            "--max-rel-iqr",
            "2.0",
            "--allow-background-build",
            "--lin-binary",
            bin.to_str().unwrap(),
            "--output",
            run_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "bench-peers read run failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let run_json_path = run_dir.join("run.json");
    let report_md = fs::read_to_string(run_dir.join("report.md")).unwrap();
    let run: Value = serde_json::from_str(&fs::read_to_string(&run_json_path).unwrap()).unwrap();
    assert_eq!(run["status"], "complete");

    // LIN-0014: Runtime Cargo feature flags saved
    let rt_features = run["runtime_features"].as_object().unwrap();
    for feat in [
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
    ] {
        assert!(
            rt_features.get(feat).and_then(Value::as_bool).is_some(),
            "missing runtime feature flag `{feat}` in {rt_features:?}"
        );
    }

    // LIN-0009, LIN-0010, LIN-0015, LIN-0016, LIN-0025..LIN-0028: Per-observation splits & resource metrics
    let observations = run["observations"].as_array().unwrap();
    assert_eq!(observations.len(), 2 * 2 * 3);
    for obs in observations {
        let cpu_ns = obs["cpu_exec_ns"].as_f64().unwrap();
        let wall_ns = obs["wall_rpc_ns"].as_f64().unwrap();
        let overhead_ns = obs["ipc_or_rpc_overhead_ns"].as_f64().unwrap();
        assert!(cpu_ns > 0.0);
        assert!(wall_ns >= cpu_ns);
        assert!((overhead_ns - (wall_ns - cpu_ns).max(0.0)).abs() < 1e-6);

        assert!(obs["prepare_ns"].as_f64().unwrap() >= 0.0);
        assert_eq!(obs["execute_samples_ns"].as_array().unwrap().len(), 4);
        assert_eq!(obs["samples_ns"].as_array().unwrap().len(), 4);
        let iters = obs["iterations"].as_u64().unwrap();
        assert_eq!(obs["actual_ops"].as_u64().unwrap(), 4 * iters);

        assert!(obs["cold_open_ns"].as_f64().unwrap() > 0.0);
        assert!(obs["cold_start_ns"].as_f64().unwrap() > 0.0);
        assert!(obs["steady_rss_bytes"].as_u64().unwrap() > 0);
        assert!(obs["peak_rss_bytes"].as_u64().unwrap() >= obs["steady_rss_bytes"].as_u64().unwrap());
        assert!(obs["cpu_time_ns"].is_u64());
    }

    // LIN-0025..LIN-0028: Resource summary per engine
    for eng in ["lin", "sqlite"] {
        let rsum = &run["resource_summary"][eng];
        assert!(rsum["steady_rss_bytes"].as_u64().unwrap() > 0);
        assert!(rsum["peak_rss_bytes"].as_u64().unwrap() > 0);
        assert!(rsum["cold_open_ns"].as_f64().unwrap() > 0.0);
        assert!(rsum["cold_start_ns"].as_f64().unwrap() > 0.0);
    }

    // LIN-0032: Thermal telemetry
    let thermal = &run["thermal_telemetry"];
    assert!(thermal["pre_run"]["canary_ns"].as_i64().unwrap() > 0);
    assert!(thermal["post_run"]["canary_ns"].as_i64().unwrap() > 0);
    assert!(thermal["canary_drift_ratio"].as_f64().unwrap() > 0.0);
    assert!(thermal["throttling_suspected"].is_boolean());

    // LIN-0034: Process repetition independence (3 repetitions -> lag-1 autocorr computed)
    let indep = &run["process_independence"]["point_get/lin"];
    assert_eq!(indep["repetitions"], 3);
    assert_eq!(indep["rep_medians_ns"].as_array().unwrap().len(), 3);
    assert!(indep["lag1_autocorr"].as_f64().unwrap().is_finite());
    assert!(indep["order_drift_slope_ns"].as_f64().unwrap().is_finite());

    // LIN-0035 & LIN-0036: Full percentile distribution + batch_average vs single_operation_latency
    let dist = &run["distributions_ns"]["point_get/lin"];
    for k in ["min", "p10", "p25", "p50", "p75", "p90", "p99", "max", "iqr", "mad", "rel_iqr"] {
        assert!(dist[k].as_f64().is_some(), "missing distribution stat `{k}`");
    }
    assert!(report_md.contains("Aggregation"));
    assert!(report_md.contains("IQR µs"));
    assert!(report_md.contains("MAD µs"));

    // LIN-0037: Uncertainty budget recorded
    assert_eq!(run["uncertainty_budget"]["max_rel_iqr"], 2.0);
    assert!(run["uncertainty_budget"]["flagged_cases"].is_array());

    // LIN-0040: `--audit-run` validates complete artifact and exits 0
    let audit = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args(["--audit-run", run_json_path.to_str().unwrap(), "--max-rel-iqr", "2.0"])
        .output()
        .unwrap();
    assert_eq!(
        audit.status.code(),
        Some(0),
        "audit failed: {}",
        String::from_utf8_lossy(&audit.stdout)
    );
    let audit_val: Value = serde_json::from_slice(&audit.stdout).unwrap();
    assert_eq!(audit_val["valid"], true);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn d01_native_insert_setup_equalization_and_extended_workload_profiles() {
    let tmp = unique_temp_dir("workloads");
    let bin = worker_binary();

    let mut engines = vec!["lin", "sqlite"];
    if has_python_module("duckdb") && has_python_module("pandas") {
        engines.push("duckdb");
    }

    // 1. LIN-0011 & LIN-0012 & LIN-0036: Equalized NativeInsert setup + single_operation_latency
    let native_dir = tmp.join("native_eq");
    let mut cmd = Command::new(python_exe());
    cmd.current_dir(repo_root())
        .arg(bench_script())
        .arg("--engines")
        .args(&engines)
        .args([
            "--cases",
            "insert_native",
            "--rows",
            "50",
            "--samples",
            "2",
            "--repeats",
            "1",
            "--allow-background-build",
            "--lin-binary",
            bin.to_str().unwrap(),
            "--output",
            native_dir.to_str().unwrap(),
        ]);
    let out = cmd.output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "native_eq failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let native_run: Value =
        serde_json::from_str(&fs::read_to_string(native_dir.join("run.json")).unwrap()).unwrap();
    for &eng in &engines {
        let contract = &native_run["native_contracts"][eng];
        assert_eq!(contract["setup_equalized"], true, "engine={eng}");
        assert!(contract["input_construct_ns"].as_f64().unwrap() > 0.0, "engine={eng}");
        assert!(contract["prepare_ns"].as_f64().unwrap() > 0.0, "engine={eng}");
        assert_eq!(
            native_run["aggregation_kinds"][format!("insert_native/{eng}")],
            "single_operation_latency"
        );
    }

    // 2. LIN-0020: Chunked streaming ingestion profile (`ingestion_1m` protocol with bounded RAM)
    let stream_dir = tmp.join("stream_ingest");
    let out_stream = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args([
            "--engines",
            "lin",
            "sqlite",
            "--workload-profile",
            "ingestion_1m",
            "--rows",
            "12000",
            "--samples",
            "1",
            "--repeats",
            "1",
            "--allow-background-build",
            "--lin-binary",
            bin.to_str().unwrap(),
            "--output",
            stream_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out_stream.status.code(),
        Some(0),
        "ingestion_1m profile failed: {}",
        String::from_utf8_lossy(&out_stream.stderr)
    );
    let stream_run: Value =
        serde_json::from_str(&fs::read_to_string(stream_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(stream_run["status"], "complete");
    assert_eq!(stream_run["native_contracts"]["lin"]["statements"], 2);

    // 3. LIN-0021..LIN-0024: Extended profiles (`wide_row`, `skewed_key`, `large_embedding` 768 & 1536, `mutation_churn`)
    for (profile, extra_args) in [
        ("wide_row", vec![]),
        ("skewed_key", vec![]),
        ("large_embedding", vec!["--embed-dim", "768"]),
        ("large_embedding", vec!["--embed-dim", "1536"]),
        ("mutation_churn", vec![]),
    ] {
        let p_dir = tmp.join(format!(
            "prof_{}_{}",
            profile,
            extra_args.last().copied().unwrap_or("default")
        ));
        let mut p_cmd = Command::new(python_exe());
        p_cmd
            .current_dir(repo_root())
            .arg(bench_script())
            .args([
                "--engines",
                "lin",
                "sqlite",
                "--workload-profile",
                profile,
                "--rows",
                "36",
                "--samples",
                "2",
                "--repeats",
                "1",
                "--allow-background-build",
                "--lin-binary",
                bin.to_str().unwrap(),
                "--output",
                p_dir.to_str().unwrap(),
            ])
            .args(&extra_args);
        let p_out = p_cmd.output().unwrap();
        assert_eq!(
            p_out.status.code(),
            Some(0),
            "profile {profile} ({extra_args:?}) failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&p_out.stdout),
            String::from_utf8_lossy(&p_out.stderr)
        );
        let p_run: Value =
            serde_json::from_str(&fs::read_to_string(p_dir.join("run.json")).unwrap()).unwrap();
        assert_eq!(p_run["status"], "complete", "profile {profile} incomplete");
    }

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn d01_background_compiler_guard_missing_peer_incomplete_and_defeat_exit_3() {
    let tmp = unique_temp_dir("gates");
    let bin = worker_binary();

    // 1. LIN-0031: Active background compiler (`rustc`/`cargo`) marks run `incomplete` (exit 2) unless overridden
    let bg_dir = tmp.join("bg_blocked");
    let bg_out = Command::new(python_exe())
        .current_dir(repo_root())
        .env("_LIN_BENCH_FAKE_PS_OUTPUT", "zsh\nrustc\nld\n")
        .arg(bench_script())
        .args([
            "--engines",
            "sqlite",
            "--cases",
            "point_get",
            "--rows",
            "41",
            "--samples",
            "2",
            "--repeats",
            "1",
            "--output",
            bg_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bg_out.status.code(), Some(2));
    let bg_run: Value =
        serde_json::from_str(&fs::read_to_string(bg_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(bg_run["background_compilation_detected"], true);
    assert_eq!(bg_run["status"], "incomplete");

    // Audit rejects unoverridden background-compiler run with exit 2 (`LIN-0040`)
    let bg_audit = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args(["--audit-run", bg_dir.join("run.json").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bg_audit.status.code(), Some(2));

    // 2. LIN-0038: Missing/unavailable peer marks `incomplete` and exits 2 even under `--require-wins`
    let miss_dir = tmp.join("missing_peer");
    let miss_out = Command::new(python_exe())
        .current_dir(repo_root())
        .env("LIN_BENCH_KUSTO_URL", "")
        .env("LIN_BENCH_KUSTO_DATABASE", "")
        .arg(bench_script())
        .args([
            "--engines",
            "lin",
            "kusto",
            "--cases",
            "point_get",
            "--rows",
            "41",
            "--samples",
            "2",
            "--repeats",
            "1",
            "--require-wins",
            "--allow-background-build",
            "--lin-binary",
            bin.to_str().unwrap(),
            "--output",
            miss_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(miss_out.status.code(), Some(2));
    let miss_run: Value =
        serde_json::from_str(&fs::read_to_string(miss_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(miss_run["status"], "incomplete");

    let miss_audit = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args([
            "--audit-run",
            miss_dir.join("run.json").to_str().unwrap(),
            "--require-wins",
        ])
        .output()
        .unwrap();
    assert_eq!(miss_audit.status.code(), Some(2));

    // 3. LIN-0039 & LIN-0040: Synthetic peer beating slow Lin worker exits 3 under `--require-wins`
    let fake_worker = tmp.join("slow_lin_worker.py");
    fs::write(
        &fake_worker,
        r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req.get("worker_version") or "rows" in req:
        print(json.dumps({"ready": True, "version": "0.7.1-synthetic-slow", "cold_open_ns": 1000.0, "runtime_features": {"derive": True}}), flush=True)
    else:
        iters = int(req.get("iterations", 1))
        samples = int(req.get("samples", 1))
        print(json.dumps({
            "samples_ns": [95000000.0] * samples,
            "execute_samples_ns": [95000000.0] * samples,
            "prepare_ns": 1000.0,
            "cpu_exec_ns": 95000000.0,
            "actual_ops": samples * iters,
            "result": [["d-20", "doc 20 wal note"]],
            "steady_rss_bytes": 4096000,
            "peak_rss_bytes": 4096000,
            "cpu_time_ns": 1000000,
        }), flush=True)
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_worker).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_worker, perms).unwrap();
    }

    let loss_dir = tmp.join("loss_gate");
    let loss_out = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args([
            "--engines",
            "lin",
            "sqlite",
            "--cases",
            "point_get",
            "--rows",
            "41",
            "--samples",
            "2",
            "--repeats",
            "2",
            "--sample-ms",
            "0.1",
            "--require-wins",
            "--allow-background-build",
            "--lin-binary",
            fake_worker.to_str().unwrap(),
            "--output",
            loss_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        loss_out.status.code(),
        Some(3),
        "expected exit 3 when peer beats Lin, got {:?}\nstderr: {}",
        loss_out.status.code(),
        String::from_utf8_lossy(&loss_out.stderr)
    );
    let loss_run: Value =
        serde_json::from_str(&fs::read_to_string(loss_dir.join("run.json")).unwrap()).unwrap();
    assert_eq!(loss_run["status"], "complete");

    let loss_audit = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args([
            "--audit-run",
            loss_dir.join("run.json").to_str().unwrap(),
            "--require-wins",
        ])
        .output()
        .unwrap();
    assert_eq!(loss_audit.status.code(), Some(3));

    // 4. LIN-0015: Tampered `actual_ops` in run.json is caught by `--audit-run` with exit 2
    let mut tampered = loss_run.clone();
    tampered["observations"][0]["actual_ops"] = Value::from(999_999);
    let tampered_path = tmp.join("tampered_run.json");
    fs::write(&tampered_path, serde_json::to_string_pretty(&tampered).unwrap()).unwrap();
    let tampered_audit = Command::new(python_exe())
        .current_dir(repo_root())
        .arg(bench_script())
        .args(["--audit-run", tampered_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(tampered_audit.status.code(), Some(2));

    let _ = fs::remove_dir_all(&tmp);
}
