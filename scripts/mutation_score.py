#!/usr/bin/env python3
"""Score the checked-in counter's conformance suite against reproducible Rust mutations."""

import argparse
from dataclasses import dataclass
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time


@dataclass(frozen=True)
class Mutation:
    name: str
    before: str
    after: str


MUTATIONS = (
    Mutation("early_error", "Some(next) => Ok(State { count: next }),",
             "Some(_) => Err(Error::Full),"),
    Mutation("stale_state", "Some(prev) => Ok(State { count: prev }),",
             "Some(_) => Ok(s),"),
    Mutation("wrong_error", "            } else {\n                Err(Error::Empty)",
             "            } else {\n                Err(Error::Full)"),
    Mutation("inclusive_upper_bound", "if s.count < 3 {", "if s.count <= 3 {"),
)
WARNING = "Exercise the mutated input with a fixture and review generation bounds and post."


def apply_mutation(source, mutation):
    if source.count(mutation.before) != 1:
        raise ValueError(f"{mutation.name}: expected exactly one source anchor")
    return source.replace(mutation.before, mutation.after, 1)


def classify(name, process_code, report):
    if not isinstance(report, dict) or report.get("schema_version") != 1:
        raise ValueError(f"{name}: unsupported verify report")
    if report.get("exit_code") == process_code:
        if process_code == 0 and report.get("passed") is True:
            conformance = report.get("conformance")
            if not isinstance(conformance, dict):
                raise ValueError(f"{name}: missing conformance counts")
            fixtures = conformance.get("fixture_cases_executed")
            random_cases = conformance.get("random_valid_cases_executed")
            if (type(fixtures) is not int or fixtures <= 0
                    or type(random_cases) is not int or random_cases < 1000):
                raise ValueError(f"{name}: incomplete counter verification")
            return {"mutation": name, "status": "survived", "stage": None, "hint": WARNING,
                    "fixtures_executed": fixtures, "random_valid_executed": random_cases}
        if (process_code == 3 and report.get("passed") is False
                and report.get("failed_stage") == "conformance"
                and report.get("stage") in ("fixtures", "proptest")
                and isinstance(report.get("code"), str) and report["code"]):
            return {"mutation": name, "status": "detected",
                    "stage": report["stage"], "code": report["code"]}
    diagnostics = report.get("diagnostics", [])
    raise ValueError(f"{name}: verification inconclusive at exit {process_code}: {diagnostics}")


def prepare_project(repo, project, weak, rewrite_runtime=True):
    shutil.copytree(
        repo / "examples" / "counter", project,
        ignore=shutil.ignore_patterns("target", ".lake", ".DS_Store", "runs"),
    )
    if rewrite_runtime:
        manifest = project / "Cargo.toml"
        runtime = str(repo / "crates" / "lean-bridge-runtime")
        manifest.write_text(apply_mutation(manifest.read_text(encoding="utf-8"), Mutation(
            "sandbox dependency", '"../../crates/lean-bridge-runtime"',
            json.dumps(runtime, ensure_ascii=False),
        )), encoding="utf-8")
    if weak:
        model = project / "spec" / "Models" / "Counter.lean"
        text = model.read_text(encoding="utf-8")
        declarations, post = text.split("def post ", 1)
        _, end = post.rsplit("\nend Spec", 1)
        model.write_text(
            declarations
            + "def post (_ : State) (_ : Event) (_ : Except Error State) : Bool := true\n"
            + "\nend Spec" + end,
            encoding="utf-8",
        )
        config = project / "lean-bridge.toml"
        config.write_text(apply_mutation(config.read_text(encoding="utf-8"), Mutation(
            "weak bounds", '"State.count" = [0, 3]', '"State.count" = [0, 1]',
        )), encoding="utf-8")
        fixtures = project / "lean-bridge" / "cases.jsonl"
        cases = fixtures.read_text(encoding="utf-8").splitlines()
        fixtures.write_text(
            "".join(line + "\n" for line in cases if json.loads(line)["name"] in {"0_inc", "0_dec"}),
            encoding="utf-8",
        )


def verify(cli, project, name):
    completed = subprocess.run(
        [cli, "verify", "--format", "json", "--seed", "42"], cwd=project,
        capture_output=True, text=True, check=False,
    )
    try:
        report = json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        raise ValueError(f"{name}: invalid verify JSON at exit {completed.returncode}: "
                         f"{completed.stderr.strip()}") from error
    return classify(name, completed.returncode, report)


def score(cli, repo, project, weak):
    prepare_project(repo, project, weak)
    if weak:
        for command in ("sync", "gen-tests"):
            subprocess.run([cli, command], cwd=project, stdout=sys.stderr, check=True)
    baseline = verify(cli, project, "baseline")
    if baseline["status"] != "survived":
        raise ValueError(f"unmodified baseline did not pass: {baseline}")

    source = project / "src" / "counter.rs"
    original = source.read_text(encoding="utf-8")
    results = []
    for mutation in MUTATIONS:
        # Cargo's incremental checks can see only whole-second mtimes on some filesystems.
        time.sleep(1.1)
        source.write_text(apply_mutation(original, mutation), encoding="utf-8")
        result = verify(cli, project, mutation.name)
        if result["status"] == "survived":
            print(f"warning: {mutation.name} survived. {result['hint']}", file=sys.stderr)
        results.append(result)

    return {
        "schema_version": 1,
        "profile": "weak" if weak else "reference",
        "seed": 42,
        "detected": sum(result["status"] == "detected" for result in results),
        "applied": len(results),
        "mutations": results,
    }


def run_generic_weak(cli, repo, root):
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(repo / name, root / name)
    ignore = shutil.ignore_patterns("target", ".lake", ".DS_Store", "runs")
    for name in ("crates", "examples/counter-poc"):
        shutil.copytree(repo / name, root / name, ignore=ignore)
    project = root / "examples" / "counter"
    prepare_project(repo, project, True, rewrite_runtime=False)
    for command in ("sync", "gen-tests"):
        subprocess.run([cli, command], cwd=project, stdout=sys.stderr, check=True)
    return subprocess.run(
        [cli, "mutate", "--format", "json", "--seed", "42",
         "--plan", project / "mutations" / "verification.toml",
         "--config", project / "lean-bridge.toml", "--workspace-root", root],
        cwd=project, check=False,
    ).returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--lean-bridge", default="lean-bridge", help="path to the built lean-bridge CLI")
    parser.add_argument("--weak-demo", action="store_true", help="use deliberately sparse synthetic coverage")
    parser.add_argument("--generic", action="store_true", help="use the mutate CLI on the weak profile")
    args = parser.parse_args()
    if args.generic and not args.weak_demo:
        parser.error("--generic requires --weak-demo")
    cli = shutil.which(args.lean_bridge)
    if cli is None:
        parser.error("lean-bridge CLI not found; build it first and pass --lean-bridge")
    try:
        with tempfile.TemporaryDirectory(prefix="lean-bridge-mutation-",
                                         dir=os.environ.get("LEAN_BRIDGE_TEST_TMPDIR")) as sandbox:
            cli = str(Path(cli).resolve())
            repo = Path(__file__).resolve().parents[1]
            if args.generic:
                return run_generic_weak(cli, repo, Path(sandbox))
            report = score(cli, repo, Path(sandbox) / "counter", args.weak_demo)
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        print(f"mutation score unavailable: {error}", file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
