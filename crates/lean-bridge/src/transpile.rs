use crate::verify::{generate_run_id, run_command_captured};
use crate::CliError;
use lean_bridge_runtime::oracle::ExitCode;
use lean_bridge_runtime::strict_json::parse_strict;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const EXTRACTOR: &str = include_str!("transpile/Extract.lean");
const LEAN_PIN: &str = "leanprover/lean4:v4.34.1";
const LEAN_IR_MARKER: &str = "LEAN_BRIDGE_IR ";
const RESULTS_MARKER: &str = "LEAN_BRIDGE_RESULTS ";
const GUARANTEE: &str = "The compiled Rust function matched Lean on the evaluated inputs. Differential testing does not formally prove translation correctness.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Ty {
    U8,
    Bool,
}

impl Ty {
    fn rust(self) -> &'static str {
        match self {
            Self::U8 => "u8",
            Self::Bool => "bool",
        }
    }
    fn boundaries(self) -> &'static [u8] {
        match self {
            Self::U8 => &[0, 1, 127, 128, 254, 255],
            Self::Bool => &[0, 1],
        }
    }
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFunction {
    arguments: Vec<Ty>,
    result: Ty,
    body: RawExpr,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExpr {
    op: String,
    args: Vec<Value>,
}

#[derive(Debug)]
enum Expr {
    Arg(usize),
    Byte(u8),
    Bool(bool),
    Binary(Binary, Box<Self>, Box<Self>),
    Not(Box<Self>),
    If(Box<Self>, Box<Self>, Box<Self>),
}

#[derive(Clone, Copy, Debug)]
enum Binary {
    Add,
    Sub,
    Mul,
    And,
    Or,
}

impl Binary {
    fn ty(self) -> Ty {
        match self {
            Self::Add | Self::Sub | Self::Mul => Ty::U8,
            Self::And | Self::Or => Ty::Bool,
        }
    }
}

#[derive(Serialize)]
struct Report {
    schema_version: u32,
    definition: String,
    lean_toolchain: &'static str,
    seed: String,
    boundary_cases: usize,
    random_cases: usize,
    passed: bool,
    guarantee: &'static str,
    rust: String,
}

pub(crate) fn run(
    dir: &Path,
    module: &str,
    definition: &str,
    seed: u64,
    json: bool,
) -> Result<String, CliError> {
    validate_name(module)?;
    validate_name(definition)?;
    let dir = fs::canonicalize(dir).map_err(|err| failure(err.to_string()))?;
    let pin =
        fs::read_to_string(dir.join("lean-toolchain")).map_err(|err| failure(err.to_string()))?;
    if crate::init::normalize_lean_version(pin.trim())? != LEAN_PIN {
        return Err(CliError::Usage(format!("transpile requires {LEAN_PIN}")));
    }
    let scratch = Scratch::create()?;
    let lean_source = scratch.0.join("BridgeExtract.lean");
    let header = format!(
        "import Lean.Elab.BuiltinEvalCommand\n\
         import Lean.Compiler.ExternAttr\n\
         import Lean.Compiler.ImplementedByAttr\n\
         import Lean.Data.Json\n\
         import {module}\n{EXTRACTOR}\nrun_cmd LeanBridgeTranspile.extract `{definition}\n",
    );
    fs::write(&lean_source, &header).map_err(|err| failure(err.to_string()))?;
    let version = command(
        "Lean version probe",
        Command::new("lake")
            .current_dir(&dir)
            .args(["env", "lean", "--version"]),
    )?;
    if version.split([',', ')']).next() != Some("Lean (version 4.34.1") {
        return Err(failure(format!("expected Lean 4.34.1, got {version}")));
    }
    let extraction = command(
        "Lean IR extraction",
        Command::new("lake")
            .current_dir(&dir)
            .args(["env", "lean"])
            .arg(&lean_source),
    )?;
    let ir: RawFunction = parse_strict(marker(&extraction, LEAN_IR_MARKER)?)
        .map_err(|err| failure(format!("invalid elaborated expression IR: {err}")))?;
    if ir.arguments.len() > 4 {
        return Err(CliError::Usage(
            "at most four arguments are supported".to_owned(),
        ));
    }
    let expr = checked(&ir.body, &ir.arguments, ir.result, 60)?;
    let (inputs, edge_count) = inputs(&ir.arguments, seed);
    let rust = render_function(&ir, &expr);
    let reference = make_reference(&header, definition, &ir.arguments, ir.result, &inputs);
    fs::write(&lean_source, reference).map_err(|err| failure(err.to_string()))?;
    let verification = command(
        "Lean differential evaluation",
        Command::new("lake")
            .current_dir(&dir)
            .args(["env", "lean"])
            .arg(&lean_source),
    )?;
    let evaluated_ir: RawFunction = parse_strict(marker(&verification, LEAN_IR_MARKER)?)
        .map_err(|err| failure(format!("invalid differential expression IR: {err}")))?;
    if ir != evaluated_ir {
        return Err(failure(
            "the Lean declaration changed between extraction and evaluation",
        ));
    }
    let reference: Vec<Value> = parse_strict(marker(&verification, RESULTS_MARKER)?)
        .map_err(|err| failure(format!("invalid Lean result vector: {err}")))?;
    let rust_source = scratch.0.join("translated.rs");
    let rust_bin = scratch
        .0
        .join(format!("translated{}", std::env::consts::EXE_SUFFIX));
    fs::write(
        &rust_source,
        make_rust_runner(&rust, &ir.arguments, &inputs),
    )
    .map_err(|err| failure(err.to_string()))?;
    command(
        "Rust differential compilation",
        Command::new("rustc")
            .args(["--edition", "2021"])
            .arg(rust_source)
            .arg("-o")
            .arg(&rust_bin),
    )?;
    let computed = command("Rust differential evaluation", &mut Command::new(rust_bin))?;
    compare(&reference, &computed, &inputs, ir.result)?;
    let report = Report {
        schema_version: 1,
        definition: definition.to_owned(),
        lean_toolchain: LEAN_PIN,
        seed: seed.to_string(),
        boundary_cases: edge_count,
        random_cases: inputs.len() - edge_count,
        passed: true,
        guarantee: GUARANTEE,
        rust,
    };
    if json {
        Ok(serde_json::to_string_pretty(&report).expect("serializable translation report"))
    } else {
        Ok(format!(
            "// {GUARANTEE}\n// {} boundary cases, {} random cases, seed {}\n{}",
            report.boundary_cases, report.random_cases, report.seed, report.rust
        ))
    }
}

fn validate_name(name: &str) -> Result<(), CliError> {
    if name.len() <= 256 && name.split('.').all(crate::ident::is_rust_lean_ident) {
        Ok(())
    } else {
        Err(CliError::Usage(
            "use a dotted Lean identifier without quoting".to_owned(),
        ))
    }
}

fn command(stage: &str, cmd: &mut Command) -> Result<String, CliError> {
    cmd.env("RUSTUP_AUTO_INSTALL", "0");
    let cmd = std::mem::replace(cmd, Command::new(""));
    let result = run_command_captured(cmd, Some(Duration::from_secs(60)), 2 * 1024 * 1024);
    if result.timed_out {
        Err(failure(format!("{stage} timed out")))
    } else if result.status_code == Some(0) {
        Ok(result.stdout.trim().to_owned())
    } else {
        Err(failure(format!(
            "{stage} failed: {}\n{}\n{}",
            result.spawn_error.unwrap_or_default(),
            result.stdout.trim(),
            result.stderr.trim(),
        )))
    }
}

fn marker<'a>(output: &'a str, prefix: &str) -> Result<&'a str, CliError> {
    let mut matches = output.lines().filter_map(|line| line.strip_prefix(prefix));
    let value = matches
        .next()
        .ok_or_else(|| failure(format!("missing {prefix}record")))?;
    if matches.next().is_some() {
        return Err(failure(format!("duplicate {prefix}records")));
    }
    Ok(value)
}

fn checked(raw: &RawExpr, types: &[Ty], required: Ty, remaining: usize) -> Result<Expr, CliError> {
    let invalid = || CliError::Usage(format!("unsupported or ill-typed '{}' expression", raw.op));
    let depth = remaining.checked_sub(1).ok_or_else(invalid)?;
    let sub = |value: &Value, ty| {
        let raw: RawExpr = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
        checked(&raw, types, ty, depth)
    };
    Ok(match (raw.op.as_str(), raw.args.as_slice()) {
        ("arg", [arg]) => {
            let i = arg
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .ok_or_else(invalid)?;
            if types.get(i) != Some(&required) {
                return Err(invalid());
            }
            Expr::Arg(i)
        }
        ("byte", [value]) if required == Ty::U8 => Expr::Byte(
            value
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(invalid)?,
        ),
        ("true" | "false", []) if required == Ty::Bool => Expr::Bool(raw.op == "true"),
        ("not", [value]) if required == Ty::Bool => Expr::Not(Box::new(sub(value, Ty::Bool)?)),
        ("if", [cond, yes, no]) => Expr::If(
            Box::new(sub(cond, Ty::Bool)?),
            Box::new(sub(yes, required)?),
            Box::new(sub(no, required)?),
        ),
        (op, [left, right]) => {
            let op = match op {
                "add" => Binary::Add,
                "sub" => Binary::Sub,
                "mul" => Binary::Mul,
                "and" => Binary::And,
                "or" => Binary::Or,
                _ => return Err(invalid()),
            };
            if op.ty() != required {
                return Err(invalid());
            }
            Expr::Binary(
                op,
                Box::new(sub(left, required)?),
                Box::new(sub(right, required)?),
            )
        }
        _ => return Err(invalid()),
    })
}

fn inputs(types: &[Ty], seed: u64) -> (Vec<Vec<u8>>, usize) {
    let mut vectors = vec![Vec::new()];
    for ty in types {
        vectors = vectors
            .iter()
            .flat_map(|prefix| {
                ty.boundaries().iter().map(move |n| {
                    let mut next = prefix.clone();
                    next.push(*n);
                    next
                })
            })
            .collect();
    }
    let edges = vectors.len();
    let mut state = seed;
    for _ in 0..128 {
        vectors.push(
            types
                .iter()
                .map(|ty| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    match ty {
                        Ty::U8 => (state >> 56) as u8,
                        Ty::Bool => (state >> 63) as u8,
                    }
                })
                .collect(),
        );
    }
    (vectors, edges)
}

fn render_function(ir: &RawFunction, expr: &Expr) -> String {
    let params = ir
        .arguments
        .iter()
        .enumerate()
        .map(|(i, ty)| format!("p{i}: {}", ty.rust()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "#[allow(unused_variables)]\npub fn transpiled({params}) -> {} {{\n    {}\n}}\n",
        ir.result.rust(),
        render_expr(expr)
    )
}

fn render_expr(expr: &Expr) -> String {
    match expr {
        Expr::Arg(i) => format!("p{i}"),
        Expr::Byte(n) => format!("{n}u8"),
        Expr::Bool(b) => b.to_string(),
        Expr::Not(value) => format!("(!{})", render_expr(value)),
        Expr::If(cond, yes, no) => format!(
            "(if {} {{ {} }} else {{ {} }})",
            render_expr(cond),
            render_expr(yes),
            render_expr(no)
        ),
        Expr::Binary(op, left, right) => {
            let (left, right) = (render_expr(left), render_expr(right));
            match op {
                Binary::Add => format!("({left}).wrapping_add({right})"),
                Binary::Sub => format!("({left}).wrapping_sub({right})"),
                Binary::Mul => format!("({left}).wrapping_mul({right})"),
                Binary::And => format!("({left} && {right})"),
                Binary::Or => format!("({left} || {right})"),
            }
        }
    }
}

fn make_reference(
    header: &str,
    definition: &str,
    types: &[Ty],
    result: Ty,
    inputs: &[Vec<u8>],
) -> String {
    let mut script = header.to_owned();
    let cast = if result == Ty::U8 { "UInt8.toNat " } else { "" };
    let _ = write!(
        script,
        "namespace LeanBridgeTranspile\nprivate def evalVector (_values : Array Nat) : Lean.Json :=\n  Lean.toJson ({cast}(_root_.{definition}"
    );
    for (index, ty) in types.iter().enumerate() {
        match ty {
            Ty::U8 => {
                let _ = write!(script, " (UInt8.ofNat (_values[{index}]!))");
            }
            Ty::Bool => {
                let _ = write!(script, " (_values[{index}]! != 0)");
            }
        }
    }
    let vectors = serde_json::to_string(inputs).expect("serializable test vectors");
    let literal = serde_json::to_string(&vectors).expect("serializable Lean string literal");
    let _ = writeln!(
        script,
        r#"))
#eval do
  let .ok data := Lean.Json.parse {literal}
    | throw (IO.userError "invalid transpiler input vectors")
  let .ok rows := (Lean.fromJson? data : Except String (Array (Array Nat)))
    | throw (IO.userError "invalid transpiler input vector shape")
  IO.println ("LEAN_BRIDGE_RESULTS " ++ (Lean.Json.arr (rows.map evalVector)).compress)
end LeanBridgeTranspile"#
    );
    script
}

fn make_rust_runner(rust: &str, types: &[Ty], inputs: &[Vec<u8>]) -> String {
    let mut source = rust.to_owned();
    let _ = writeln!(
        source,
        "fn main() {{\n    let inputs: &[[u8; {}]] = &[",
        types.len()
    );
    for input in inputs {
        let _ = writeln!(source, "        {input:?},");
    }
    let args = types
        .iter()
        .enumerate()
        .map(|(index, ty)| match ty {
            Ty::U8 => format!("_input[{index}]"),
            Ty::Bool => format!("_input[{index}] != 0"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(
        source,
        "    ];\n    for _input in inputs {{\n        println!(\"{{}}\", transpiled({}));\n    }}\n}}",
        args
    );
    source
}

fn compare(
    reference: &[Value],
    actual: &str,
    inputs: &[Vec<u8>],
    result: Ty,
) -> Result<(), CliError> {
    let lines = actual.lines().collect::<Vec<_>>();
    if reference.len() != inputs.len() || lines.len() != inputs.len() {
        return Err(failure(
            "differential result count does not match the input vectors",
        ));
    }
    for ((reference, actual), input) in reference.iter().zip(lines).zip(inputs) {
        let agrees = match result {
            Ty::U8 => reference
                .as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .is_some_and(|n| Some(n) == actual.parse::<u8>().ok()),
            Ty::Bool => reference
                .as_bool()
                .is_some_and(|b| Some(b) == actual.parse::<bool>().ok()),
        };
        if !agrees {
            return Err(CliError::VerifyFailure {
                code: ExitCode::ConformanceFailure,
                message: format!(
                    "differential mismatch at {input:?}: Lean={reference}, Rust={actual}"
                ),
            });
        }
    }
    Ok(())
}

fn failure(message: impl Into<String>) -> CliError {
    CliError::VerifyFailure {
        code: ExitCode::RuntimeOrIpcError,
        message: message.into(),
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn create() -> Result<Self, CliError> {
        let base = std::env::var_os("LEAN_BRIDGE_TEST_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path = crate::verify::abs_path(&base)
            .join(format!("lean-bridge-transpile-{}", generate_run_id()));
        fs::create_dir(&path).map_err(|err| failure(err.to_string()))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_wire_expressions_before_rust_generation() {
        use serde_json::json;

        let arg = json!({"op":"arg","args":[0]});
        let boolean = json!({"op":"true","args":[]});
        let byte = json!({"op":"byte","args":[255]});
        let validate = |raw: Value, result, limit| {
            checked(
                &serde_json::from_value(raw).unwrap(),
                &[Ty::U8],
                result,
                limit,
            )
        };
        let product = json!({"op":"mul","args":[arg,byte]});
        assert!(validate(product.clone(), Ty::U8, 2).is_ok());
        assert!(validate(product.clone(), Ty::U8, 1).is_err());
        assert!(validate(product, Ty::Bool, 2).is_err());
        for malformed in [
            json!({"op":"arg","args":[1]}),
            json!({"op":"byte","args":[256]}),
            json!({"op":"if","args":[byte,byte,byte]}),
            json!({"op":"if","args":[boolean,byte,boolean]}),
            json!({"op":"sub","args":[byte]}),
            json!({"op":"call","args":[byte,byte]}),
        ] {
            assert!(validate(malformed, Ty::U8, 3).is_err());
        }
    }

    #[test]
    fn requires_unambiguous_records_and_module_identifiers() {
        assert_eq!(marker("note\nIR {}\n", "IR ").unwrap(), "{}");
        assert!(marker("unrelated diagnostic", "IR ").is_err());
        assert!(marker("IR {}\nIR {}", "IR ").is_err());
        assert!(validate_name("Example.Valid").is_ok());
        assert!(validate_name("Example..Invalid").is_err());
    }

    #[test]
    fn differential_results_require_every_vector_and_exact_result_type() {
        let inputs = [vec![0], vec![1]];
        let numbers = [Value::from(0), Value::from(1)];
        assert!(compare(&numbers, "0\n1", &inputs, Ty::U8).is_ok());
        assert!(compare(&numbers, "0", &inputs, Ty::U8).is_err());
        assert!(compare(&numbers, "1\n0", &inputs, Ty::U8).is_err());
        assert!(compare(&numbers, "false\ntrue", &inputs, Ty::Bool).is_err());
    }
}
