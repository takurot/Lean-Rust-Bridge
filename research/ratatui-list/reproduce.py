#!/usr/bin/env python3
"""Run the paired Ratatui experiment in a new results directory."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import time

HERE = Path(__file__).resolve().parent
RATATUI = "https://github.com/ratatui/ratatui.git"
FIXED = "0b1cb6364dc76f8e827b2c417a43a3411c38dcd2"
HISTORICAL = "ecfd84e22aef9862a2d43940daa40dbd49b4085e"
STATE_SOURCE = Path("ratatui-widgets/src/list/state.rs")
TEST_HASH = "133ee3ea5991be68dc0f184c6dfed63b02a34f9f363ad0476a2b024fb82a7d23"
NATIVE = ["cargo", "test", "--locked", "-p", "ratatui-widgets", "--lib", "list::state::tests"]
MUTATIONS = {
    "skip_item": (
        """pub fn select_next(&mut self) {
        if self.selected.is_none() {
            self.select_first();
        } else {
            self.scroll_down_by(1);""",
        """pub fn select_next(&mut self) {
        if self.selected.is_none() {
            self.select_first();
        } else {
            self.scroll_down_by(2);""",
    ),
    "inflated_count": ("self.item_count = Some(item_count);",
                       "self.item_count = Some(item_count.saturating_add(1));"),
}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run(args, cwd, env, output, label, required=True):
    print(label, flush=True)
    start = time.monotonic()
    with (output / f"{label}.stdout").open("wb") as stdout:
        with (output / f"{label}.stderr").open("wb") as stderr:
            result = subprocess.run(args, cwd=cwd, env=env, stdout=stdout, stderr=stderr)
    elapsed = time.monotonic() - start
    if required and result.returncode != 0:
        raise SystemExit(f"{label} exited {result.returncode}. See {output / f'{label}.stderr'}.")
    return result.returncode, elapsed


def create_probe(probe, upstream):
    shutil.copytree(HERE / "probe", probe)
    paths = {
        "ratatui-core": upstream / "ratatui-core",
        "ratatui-widgets": upstream / "ratatui-widgets",
        "lean-bridge-runtime": HERE.parents[1] / "crates/lean-bridge-runtime",
    }
    manifest = """[package]
name = "ratatui-list-navigation-probe"
version = "0.1.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
"""
    for name in ("ratatui-core", "ratatui-widgets"):
        manifest += f"{name} = {{ path = {json.dumps(str(paths[name]))} }}\n"
    manifest += """
[dev-dependencies]
proptest = "1"
serde = { version = "1.0", features = ["derive"] }
"""
    manifest += f'lean-bridge-runtime = {{ path = {json.dumps(str(paths["lean-bridge-runtime"]))} }}\n'
    (probe / "Cargo.toml").write_text(manifest, encoding="utf-8")
    shutil.copyfile(HERE / "probe.Cargo.lock", probe / "Cargo.lock")


def classify_native(code, log):
    result = re.search(r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed;",
                       log, re.MULTILINE)
    if not result:
        return {"outcome": "inconclusive"}
    verdict, passed, failed = result.groups()
    if code == 0 and verdict == "ok" and int(passed) > 0 and failed == "0":
        outcome = "passed"
    elif code == 101 and verdict == "FAILED" and int(failed) > 0:
        outcome = "detected"
    else:
        outcome = "inconclusive"
    return {"outcome": outcome, "passed_tests": int(passed), "failed_tests": int(failed)}


def classify_bridge(code, log, expected_exhaustive_count):
    try:
        report = json.loads(log)
    except json.JSONDecodeError:
        return {"outcome": "inconclusive"}
    if (not isinstance(report, dict) or report.get("target") != "ListNav"
            or report.get("schema_version") != 1 or report.get("exit_code") != code):
        return {"outcome": "inconclusive"}
    if code == 0 and report.get("passed") is True:
        conformance = report.get("conformance") or {}
        executed = conformance.get("exhaustive_valid_cases_executed")
        if executed == expected_exhaustive_count:
            return {"outcome": "passed", "exhaustive_valid_cases": executed}
    failure_codes = {"RESULT_TAG_MISMATCH", "RESULT_VALUE_MISMATCH", "INVARIANT_VIOLATION",
                     "POSTCONDITION_VIOLATION", "RUST_PANIC"}
    if (code == 3 and report.get("passed") is False and report.get("failed_stage") == "conformance"
            and report.get("stage") in ("fixtures", "exhaustive")
            and report.get("code") in failure_codes and isinstance(report.get("input"), dict)):
        return {"outcome": "detected", "stage": report["stage"], "code": report["code"],
                "input": report.get("input")}
    return {"outcome": "inconclusive"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bridge", required=True, type=Path, help="built lean-bridge binary")
    parser.add_argument("--output", required=True, type=Path, help="new directory for artifacts")
    args = parser.parse_args()
    bridge = args.bridge.resolve(strict=True)
    output = args.output.resolve()
    output.mkdir()
    env = dict(os.environ, CARGO_BUILD_JOBS="1", RUST_TEST_THREADS="1",
               CARGO_TARGET_DIR=str(output / "target"))
    upstream = output / "upstream"
    upstream.mkdir()
    probe = output / "probe"
    run(["git", "init", "--quiet"], upstream, env, output, "initialize")
    run(["git", "fetch", "--depth=2", RATATUI, FIXED], upstream, env, output, "fetch")
    tools = {}
    for program, version_args in (("cargo", ["--version"]), ("rustc", ["--version", "--verbose"]),
                                  ("lean-bridge", ["--version"])):
        binary = str(bridge) if program == "lean-bridge" else program
        label = f"version-{program}"
        run([binary, *version_args], output, env, output, label)
        tools[program] = (output / f"{label}.stdout").read_text().strip()

    rows = {}
    summary = {"platform": platform.platform(), "tools": tools, "historical": HISTORICAL,
               "fixed": FIXED, "native_test_sha256": TEST_HASH, "rows": rows}

    for label, revision in (("fixed", FIXED), ("historical", HISTORICAL),
                            *((mutation, FIXED) for mutation in MUTATIONS)):
        # Allow timestamp-based Cargo checks to see each source rewrite.
        if rows:
            time.sleep(1.1)
        run(["git", "checkout", "--quiet", "--force", "--detach", revision],
            upstream, env, output, f"{label}-checkout")
        state = upstream / STATE_SOURCE
        source = state.read_text(encoding="utf-8")
        tests = source[source.index("#[cfg(test)]\nmod tests {"):]
        if hashlib.sha256(tests.encode()).hexdigest() != TEST_HASH:
            raise SystemExit(f"{label}: upstream comparison tests changed")
        if label in MUTATIONS:
            before, after = MUTATIONS[label]
            if source.count(before) != 1:
                raise SystemExit(f"{label}: expected one upstream source anchor")
            state.write_text(source.replace(before, after, 1), encoding="utf-8")
            run(["git", "diff", "--", str(STATE_SOURCE)], upstream, env, output,
                f"{label}-patch")

        native_code, native_time = run(NATIVE, upstream, env, output, f"{label}-native",
                                       required=False)
        native = classify_native(native_code, (output / f"{label}-native.stdout").read_text())
        if not probe.exists():
            create_probe(probe, upstream)
            summary["probe_lock_sha256"] = digest(probe / "Cargo.lock")
            for command in ("sync", "gen-tests"):
                run([str(bridge), command], probe, env, output, f"initial-{command}")
        bridge_code, bridge_time = run([str(bridge), "verify", "--format", "json"], probe,
                                       env, output, f"{label}-bridge", required=False)
        conformance = classify_bridge(bridge_code, (output / f"{label}-bridge.stdout").read_text(), 10)
        rows[label] = {"revision": revision,
                       "native": dict(native, exit_code=native_code, seconds=native_time),
                       "bridge": dict(conformance, exit_code=bridge_code, seconds=bridge_time)}
        (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    time.sleep(1.1)
    run(["git", "checkout", "--quiet", "--force", "--detach", FIXED],
        upstream, env, output, "warm-checkout")
    warm = []
    for trial in ("warmup", "1", "2", "3"):
        _, native_time = run(NATIVE, upstream, env, output, f"warm-{trial}-native")
        label = f"warm-{trial}-bridge"
        bridge_code, bridge_time = run([str(bridge), "verify", "--format", "json"], probe,
                                       env, output, label)
        if classify_bridge(bridge_code, (output / f"{label}.stdout").read_text(), 10)["outcome"] != "passed":
            raise SystemExit(f"{label}: incomplete conformance run")
        if trial != "warmup":
            warm.append({"native_seconds": native_time, "additional_bridge_seconds": bridge_time})
    summary["warm_runs"] = warm

    time.sleep(1.1)
    run(["git", "apply", "--directory=probe", str(HERE / "first.patch")],
        output, env, output, "maintenance-patch")
    for command in ("sync", "gen-tests"):
        run([str(bridge), command], probe, env, output, f"maintenance-{command}")
    label = "maintenance-bridge"
    code, seconds = run([str(bridge), "verify", "--format", "json"], probe, env, output, label,
                        required=False)
    maintenance = classify_bridge(code, (output / f"{label}.stdout").read_text(), 20)
    summary["maintenance"] = dict(maintenance, exit_code=code, seconds=seconds)
    (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    if (rows["fixed"]["native"]["outcome"] != "passed"
            or rows["fixed"]["bridge"]["outcome"] != "passed"
            or rows["historical"]["bridge"]["outcome"] != "detected"
            or maintenance["outcome"] != "passed"
            or any(row[lane]["outcome"] == "inconclusive"
                   for row in rows.values() for lane in ("native", "bridge"))):
        raise SystemExit("Experiment expectations did not pass. See summary.json.")


if __name__ == "__main__":
    main()
