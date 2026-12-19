#!/usr/bin/env python3

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def run(bridge, project, name, exit_code, *args):
    result = subprocess.run([bridge, *args], cwd=project, stdout=subprocess.PIPE)
    report = project / f"{name}.json"
    report.write_bytes(result.stdout)
    require(
        result.returncode == exit_code,
        f"{name} exited {result.returncode}, expected {exit_code}. See {report}",
    )
    data = json.loads(result.stdout)
    require(data["exit_code"] == exit_code, f"Unexpected exit code in {report}")
    return data


def main():
    parser = argparse.ArgumentParser(description="Run the AMR regression and replay demo.")
    parser.add_argument("lean_bridge", type=Path, help="Path to the compiled lean-bridge CLI")
    parser.add_argument("--promote", action="store_true", help="also verify the promoted fixture")
    args = parser.parse_args()
    bridge = args.lean_bridge.resolve(strict=True)
    example = Path(__file__).resolve().parent
    runtime = example.parents[1] / "crates" / "lean-bridge-runtime"
    scratch = Path(
        tempfile.mkdtemp(prefix="amr-task-fsm-", dir=os.getenv("LEAN_BRIDGE_TEST_TMPDIR"))
    ).resolve()
    project = scratch / "project"
    os.environ["CARGO_TARGET_DIR"] = str(project / "target")
    print(f"Demo artifacts: {project}", flush=True)
    shutil.copytree(example, project, ignore=shutil.ignore_patterns("target", ".lake", ".DS_Store"))
    manifest = project / "Cargo.toml"
    manifest.write_text(
        manifest.read_text().replace(
            '"../../crates/lean-bridge-runtime"', json.dumps(runtime.as_posix())
        )
    )

    for command in ("sync", "gen-tests"):
        subprocess.run([bridge, command, "--check"], cwd=project, check=True)
    baseline = run(bridge, project, "baseline", 0, "verify", "--format", "json")
    require(baseline["audit"]["passed"], "Lean audit did not pass")
    fixtures = (project / "lean-bridge" / "cases.jsonl").read_text().splitlines()
    require(
        baseline["conformance"]["fixture_cases_executed"] == len(fixtures),
        "Verification did not run every fixture",
    )
    require(
        baseline["conformance"]["random_valid_cases_executed"] >= 1000,
        "Fewer than 1,000 valid PBT cases",
    )

    task = project / "src" / "task.rs"
    correct = task.read_text()
    arm = "        (Phase::Assigned | Phase::Executing | Phase::Paused, Event::Assign) => {\n"
    regression = "        (Phase::Executing, Event::Assign) if s.priority > 1 => Phase::Assigned,\n"
    require(correct.count(arm) == 1, "Cannot locate the AMR assignment arm")
    time.sleep(1.1)
    task.write_text(correct.replace(arm, regression + arm))
    try:
        broken = run(bridge, project, "broken", 3, "verify", "--format", "json")
        case_path = project / broken["replay_file"]
        case = json.loads(case_path.read_text())
        require(case["stage"] == "proptest", "Regression was not found during PBT")
        require(case["failure_code"] == "RESULT_TAG_MISMATCH", "Unexpected failure classification")
        require(case["shrink_steps"] > 0, "PBT did not shrink the counterexample")
        original = case["original_input"]
        shrunk = case["shrunk_input"]
        for sample in (original, shrunk):
            require(
                sample["state"]["phase"]["tag"] == "Executing" and sample["event"]["tag"] == "Assign",
                "Counterexample does not demonstrate double assignment",
            )
        require(
            1 < int(shrunk["state"]["priority"]) < int(original["state"]["priority"]),
            "Shrinking did not reduce the failing priority",
        )
        repeated = run(bridge, project, "broken-replay", 3, "replay", case_path, "--format", "json")
        require(repeated["same_failure_classification"], "Replay did not reproduce the same failure")
        if args.promote:
            fixture_path = project / "lean-bridge" / "cases.jsonl"
            fixture_bytes = fixture_path.read_bytes()
            original_case_bytes = case_path.read_bytes()
            preview = subprocess.check_output([bridge, "promote", case_path, "--dry-run"], cwd=project)
            require(b"AlreadyActive" in preview, "Preview omitted the expected fixture result")
            require(fixture_path.read_bytes() == fixture_bytes, "Preview changed cases.jsonl")
            expected_path = project / "approved-expected.json"
            expected_path.write_text('{"err":{"tag":"TerminalTask"}}', encoding="utf-8")
            wrong = subprocess.run(
                [bridge, "promote", case_path, "--approve", "--expected-file", expected_path],
                cwd=project,
                capture_output=True,
            )
            require(wrong.returncode != 0, "Promotion accepted the wrong reviewed expectation")
            require(fixture_path.read_bytes() == fixture_bytes, "Rejected promotion changed cases.jsonl")
            expected_path.write_text('{"err":{"tag":"AlreadyActive"}}', encoding="utf-8")
            apply = [bridge, "promote", case_path, "--approve", "--expected-file", expected_path]
            subprocess.run(apply, check=True, cwd=project)
            appended = fixture_path.read_bytes()
            require(appended.startswith(fixture_bytes), "Promotion changed existing fixtures")
            require(len(appended.splitlines()) == len(fixtures) + 1, "Expected one appended fixture")
            subprocess.run(apply, check=True, cwd=project)
            require(fixture_path.read_bytes() == appended, "Promotion created a duplicate")
            require(case_path.read_bytes() == original_case_bytes, "Promotion changed the saved case")
            failed = run(bridge, project, "promoted-broken", 3, "verify", "--format", "json")
            new_case = json.loads((project / failed["replay_file"]).read_bytes())
            require(new_case["stage"] == "fixtures", "Promoted regression did not fail at fixtures")
    finally:
        time.sleep(1.1)
        task.write_text(correct)

    fixed = run(bridge, project, "fixed-replay", 0, "replay", case_path, "--format", "json")
    require(fixed["resolved"], "Replay did not confirm the fix")
    if args.promote:
        verified = run(bridge, project, "promoted-fixed", 0, "verify", "--format", "json")
        require(
            verified["conformance"]["fixture_cases_executed"] == len(fixtures) + 1,
            "The corrected implementation did not verify the promoted fixture",
        )
    reference = baseline["execution_record"]["hashes"]
    for report in (broken, fixed):
        hashes = report["execution_record"]["hashes"]
        names = ("ir", "config", "lean_model", "lean_proof")
        if report is broken or not args.promote:
            names += ("cases_file",)
        for name in names:
            require(hashes[name] == reference[name], f"The demo modified {name}")
    print(f"Verified, shrunk, and replayed {case_path}")


if __name__ == "__main__":
    main()
