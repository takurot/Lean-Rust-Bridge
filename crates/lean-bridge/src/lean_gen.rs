//! Deterministic Lean 4 (`v4.34.1`) code generator for Generated modules and initial scaffolds.

use crate::ident::{
    is_lean_enum_variant_collision, is_lean_generated_type_collision,
    is_lean_struct_field_collision, is_reserved_generated_module_name, is_rust_lean_ident,
    is_valid_target_id_ident,
};
use crate::ir::{IrDocument, IrPrimitive, IrTypeDef, IrTypeKind, IrTypeRef};
use crate::sync_engine::{ManagedFile, MarkerKind, ScaffoldFile};
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use thiserror::Error;

/// Generated Lean 4 files keyed by POSIX paths relative to `<lean_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedLeanBundle {
    pub managed_files: BTreeMap<String, ManagedFile>,
    pub scaffold_files: BTreeMap<String, ScaffoldFile>,
}

/// Errors raised when generating Lean modules from Normalized IR.
#[derive(Debug, Error)]
pub enum LeanGenError {
    #[error("invalid target identifier or digest for Lean generation: {0}")]
    InvalidInput(String),
    #[error("unknown model type reference '{0}' in IR")]
    UnknownModelReference(String),
    #[error("cyclic model type dependency involving '{0}'")]
    CyclicTypes(String),
}

impl LeanGenError {
    /// All IR / naming errors map to `ExitCode::ConfigOrSyntaxError` (4).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

/// Generates all deterministic Lean 4 managed modules and initial user scaffolds from `IrDocument`.
pub fn generate_lean_bundle(
    ir: &IrDocument,
    ir_digest: &str,
) -> Result<GeneratedLeanBundle, LeanGenError> {
    validate_ir_for_lean_gen(ir, ir_digest)?;
    let ordered_types = topological_sort_types(&ir.types)?;

    let header = MarkerKind::Lean.format_header(ir.ir_version, ir_digest);
    let target = &ir.target_id;

    let mut managed_files = BTreeMap::new();
    managed_files.insert(
        format!("Generated/{target}.lean"),
        ManagedFile {
            content: render_target_types(ir, &ordered_types, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );
    managed_files.insert(
        "Generated/Goals.lean".to_owned(),
        ManagedFile {
            content: render_goals_module(ir, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );
    managed_files.insert(
        "Generated/Audit.lean".to_owned(),
        ManagedFile {
            content: render_audit_module(ir, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );

    let mut scaffold_files = BTreeMap::new();
    scaffold_files.insert(
        format!("Models/{target}.lean"),
        ScaffoldFile {
            content: render_models_scaffold(ir).into_bytes(),
        },
    );
    scaffold_files.insert(
        format!("Proofs/{target}.lean"),
        ScaffoldFile {
            content: render_proofs_scaffold(ir).into_bytes(),
        },
    );

    Ok(GeneratedLeanBundle {
        managed_files,
        scaffold_files,
    })
}

fn validate_ir_for_lean_gen(ir: &IrDocument, ir_digest: &str) -> Result<(), LeanGenError> {
    if ir_digest.len() != 64 || !ir_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LeanGenError::InvalidInput(format!(
            "ir_digest must be a 64-char hex SHA-256 digest, got '{ir_digest}'"
        )));
    }
    if !is_valid_target_id_ident(&ir.target_id)
        || is_reserved_generated_module_name(&ir.target_id)
        || is_lean_generated_type_collision(&ir.target_id)
    {
        return Err(LeanGenError::InvalidInput(format!(
            "invalid or reserved target.id '{}'",
            ir.target_id
        )));
    }
    let tr = &ir.transition.name;
    if !is_rust_lean_ident(tr) || is_lean_generated_type_collision(tr) {
        return Err(LeanGenError::InvalidInput(format!(
            "invalid or reserved transition name '{tr}'"
        )));
    }

    let mut type_map = BTreeMap::new();
    for ty in &ir.types {
        if !is_rust_lean_ident(&ty.name) || is_lean_generated_type_collision(&ty.name) {
            return Err(LeanGenError::InvalidInput(format!(
                "invalid or reserved model type '{}'",
                ty.name
            )));
        }
        if ty.name == *tr {
            return Err(LeanGenError::InvalidInput(format!(
                "model type '{}' collides with transition function '{}'",
                ty.name, tr
            )));
        }
        if type_map.insert(ty.name.as_str(), ty).is_some() {
            return Err(LeanGenError::InvalidInput(format!(
                "duplicate model type '{}'",
                ty.name
            )));
        }
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                if fields.is_empty() {
                    return Err(LeanGenError::InvalidInput(format!(
                        "struct '{}' cannot be empty",
                        ty.name
                    )));
                }
                for f in fields {
                    if !is_rust_lean_ident(&f.name) || is_lean_struct_field_collision(&f.name) {
                        return Err(LeanGenError::InvalidInput(format!(
                            "invalid or reserved struct field '{}.{}'",
                            ty.name, f.name
                        )));
                    }
                }
            }
            IrTypeKind::Enum { variants } => {
                if variants.is_empty() {
                    return Err(LeanGenError::InvalidInput(format!(
                        "enum '{}' cannot be empty",
                        ty.name
                    )));
                }
                for v in variants {
                    if !is_rust_lean_ident(&v.name) || is_lean_enum_variant_collision(&v.name) {
                        return Err(LeanGenError::InvalidInput(format!(
                            "invalid or reserved enum variant '{}::{}'",
                            ty.name, v.name
                        )));
                    }
                }
            }
        }
    }

    for role in [
        ir.transition.state_type.as_str(),
        ir.transition.event_type.as_str(),
        ir.transition.error_type.as_str(),
    ] {
        if !type_map.contains_key(role) {
            return Err(LeanGenError::UnknownModelReference(role.to_owned()));
        }
    }

    let event_ty = type_map[ir.transition.event_type.as_str()];
    match &event_ty.kind {
        IrTypeKind::Enum { variants } if variants.iter().all(|v| v.payload.is_none()) => {}
        _ => {
            return Err(LeanGenError::InvalidInput(format!(
                "Event type '{}' must be a unit-only enum",
                event_ty.name
            )));
        }
    }

    Ok(())
}

/// Deterministically sorts types so dependencies appear before dependents, preserving IR order on ties.
fn topological_sort_types(types: &[IrTypeDef]) -> Result<Vec<&IrTypeDef>, LeanGenError> {
    let n = types.len();
    let mut name_to_idx = BTreeMap::new();
    for (idx, ty) in types.iter().enumerate() {
        name_to_idx.insert(ty.name.as_str(), idx);
    }

    let mut in_degree = vec![0usize; n];
    let mut dependents = vec![BTreeSet::<usize>::new(); n];

    for (u, ty) in types.iter().enumerate() {
        let mut deps = BTreeSet::new();
        let refs: Vec<&IrTypeRef> = match &ty.kind {
            IrTypeKind::Struct { fields } => fields.iter().map(|f| &f.ty).collect(),
            IrTypeKind::Enum { variants } => {
                variants.iter().filter_map(|v| v.payload.as_ref()).collect()
            }
        };
        for ty_ref in refs {
            if let IrTypeRef::Model(dep_name) = ty_ref {
                let &dep_idx = name_to_idx
                    .get(dep_name.as_str())
                    .ok_or_else(|| LeanGenError::UnknownModelReference(dep_name.clone()))?;
                if dep_idx == u {
                    return Err(LeanGenError::CyclicTypes(ty.name.clone()));
                }
                deps.insert(dep_idx);
            }
        }
        in_degree[u] = deps.len();
        for dep_idx in deps {
            dependents[dep_idx].insert(u);
        }
    }

    let mut ready = BTreeSet::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.insert(idx);
        }
    }

    let mut ordered = Vec::with_capacity(n);
    while let Some(v) = ready.pop_first() {
        ordered.push(&types[v]);
        for &u in &dependents[v] {
            in_degree[u] -= 1;
            if in_degree[u] == 0 {
                ready.insert(u);
            }
        }
    }

    if ordered.len() != n {
        let cyclic_name = in_degree
            .iter()
            .enumerate()
            .find(|(_, &deg)| deg > 0)
            .map(|(i, _)| types[i].name.clone())
            .unwrap_or_else(|| "<unknown>".to_owned());
        return Err(LeanGenError::CyclicTypes(cyclic_name));
    }

    Ok(ordered)
}

fn format_lean_type_ref(ty: &IrTypeRef, seen_field_names: &BTreeSet<&str>) -> String {
    match ty {
        IrTypeRef::Primitive(p) => {
            let name = p.lean_name();
            if seen_field_names.contains(name) {
                format!("_root_.{name}")
            } else {
                name.to_owned()
            }
        }
        IrTypeRef::Model(name) => {
            if seen_field_names.contains(name.as_str()) {
                format!("_root_.Spec.{name}")
            } else {
                name.clone()
            }
        }
    }
}

fn render_target_types(ir: &IrDocument, ordered: &[&IrTypeDef], header: &str) -> String {
    let mut out = String::new();
    out.push_str(header);
    out.push_str("\nnamespace Spec\n\n");

    for ty in ordered {
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                let _ = writeln!(out, "structure {} where", ty.name);
                let mut seen_fields = BTreeSet::new();
                for f in fields {
                    let ty_str = format_lean_type_ref(&f.ty, &seen_fields);
                    let _ = writeln!(out, "  {} : {ty_str}", f.name);
                    seen_fields.insert(f.name.as_str());
                }
                out.push_str("  deriving Repr, DecidableEq\n\n");
            }
            IrTypeKind::Enum { variants } => {
                let empty_seen = BTreeSet::new();
                let _ = writeln!(out, "inductive {} where", ty.name);
                for v in variants {
                    match &v.payload {
                        None => {
                            let _ = writeln!(out, "  | {}", v.name);
                        }
                        Some(payload_ty) => {
                            let ty_str = format_lean_type_ref(payload_ty, &empty_seen);
                            let _ = writeln!(out, "  | {} (value : {ty_str})", v.name);
                        }
                    }
                }
                out.push_str("  deriving Repr, DecidableEq\n\n");
            }
        }
    }

    let _ = writeln!(
        out,
        "abbrev Step := {} → {} → Except {} {}\n",
        ir.transition.state_type,
        ir.transition.event_type,
        ir.transition.error_type,
        ir.transition.state_type
    );
    let _ = writeln!(
        out,
        "-- Strict JSON codecs for Generated.{} are attached in the wire codec pass (must remain total/non-partial).\n",
        ir.target_id
    );
    out.push_str("end Spec\n");
    out
}

fn render_goals_module(ir: &IrDocument, header: &str) -> String {
    let target = &ir.target_id;
    let state = &ir.transition.state_type;
    let event = &ir.transition.event_type;
    let err = &ir.transition.error_type;
    let trans = &ir.transition.name;

    format!(
        "{header}\nimport Models.{target}\n\nnamespace Spec\n\n\
def validResult (r : Except _root_.Spec.{err} _root_.Spec.{state}) : Bool :=\n  \
  match r with\n  \
  | .ok t    => _root_.Spec.inv t\n  \
  | .error _ => true\n\n\
def InitGoal : Prop := _root_.Spec.inv _root_.Spec.initial = true\n\n\
def StepGoal : Prop :=\n  \
  ∀ (s : _root_.Spec.{state}) (e : _root_.Spec.{event}), _root_.Spec.inv s = true →\n    \
    _root_.Spec.validResult (_root_.Spec.{trans} s e) = true ∧ _root_.Spec.post s e (_root_.Spec.{trans} s e) = true\n\n\
end Spec\n"
    )
}

fn render_audit_module(ir: &IrDocument, header: &str) -> String {
    let target = &ir.target_id;
    let trans = &ir.transition.name;
    // Keep indentation/formatting uniform and LF-terminated across OSes.
    format!(
        r#"{header}
import Lean
import Generated.Goals
import Proofs.{target}

-- Kernel compile-time goal type checks (docs/SPEC.md §5 item 2)
example : Spec.InitGoal := Spec.init_ok
example : Spec.StepGoal := Spec.step_ok

namespace BridgeAudit

open Lean

def allowedAxioms : Array Name := #[
  `propext,
  `Classical.choice,
  `Quot.sound
]

structure RootSpec where
  name : Name
  expectedModule : Name
  kind : String
  checkComputable : Bool

def rootSpecs : Array RootSpec := #[
  {{ name := `Spec.init_ok,     expectedModule := `Proofs.{target},  kind := "theorem",    checkComputable := false }},
  {{ name := `Spec.step_ok,     expectedModule := `Proofs.{target},  kind := "theorem",    checkComputable := false }},
  {{ name := `Spec.initial,     expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.inv,         expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.{trans},     expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.post,        expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.validResult, expectedModule := `Generated.Goals, kind := "definition", checkComputable := true }},
  {{ name := `Spec.InitGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false }},
  {{ name := `Spec.StepGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false }}
]

def collectProjectModules (env : Environment) (localLibReal : System.FilePath) : IO NameSet := do
  let sep := System.FilePath.pathSeparator.toString
  let rawPrefix := localLibReal.toString
  let prefixStr := if rawPrefix.endsWith sep then rawPrefix else rawPrefix ++ sep
  let mut mods : NameSet := {{}}
  for modName in env.allImportedModuleNames do
    if modName == `Generated.Audit || modName == `Generated.Oracle then
      continue
    try
      let oleanPath ← Lean.findOLean modName
      let realOlean ← IO.FS.realPath oleanPath
      if realOlean.toString.startsWith prefixStr then
        mods := mods.insert modName
    catch _ =>
      pure ()
  return mods

def moduleNameOf (env : Environment) (declName : Name) : Option Name :=
  match env.getModuleIdxFor? declName with
  | some idx =>
    let mods := env.allImportedModuleNames
    mods[idx.toNat]?
  | none => none

def cinfoKind (c : ConstantInfo) : String :=
  match c with
  | .axiomInfo _  => "axiom"
  | .defnInfo _   => "definition"
  | .thmInfo _    => "theorem"
  | .opaqueInfo _ => "opaque"
  | .quotInfo _   => "quot"
  | .inductInfo _ => "inductive"
  | .ctorInfo _   => "ctor"
  | .recInfo _    => "recursor"

def collectReachableProjectConsts
    (env : Environment) (projectMods : NameSet) (roots : Array Name) : Array Name := Id.run do
  let mut visited : NameSet := {{}}
  let mut stack : List Name := roots.toList
  let mut result : Array Name := #[]
  while !stack.isEmpty do
    match stack with
    | [] => break
    | cur :: rest =>
      stack := rest
      if visited.contains cur then
        continue
      visited := visited.insert cur
      if let some modName := moduleNameOf env cur then
        if projectMods.contains modName then
          result := result.push cur
      if let some cinfo := env.find? cur then
        let mut deps : NameSet := {{}}
        for d in cinfo.type.getUsedConstants do
          deps := deps.insert d
        match cinfo with
        | .defnInfo v   => for d in v.value.getUsedConstants do deps := deps.insert d
        | .thmInfo v    => for d in v.value.getUsedConstants do deps := deps.insert d
        | .opaqueInfo v => for d in v.value.getUsedConstants do deps := deps.insert d
        | .inductInfo v => for d in v.ctors do deps := deps.insert d
        | _             => pure ()
        for d in deps.toList do
          if !visited.contains d then
            stack := d :: stack
  return result

def jsonViolation (name modName kind detail : String) : Json :=
  Json.mkObj [
    ("name", Json.str name),
    ("module", Json.str modName),
    ("kind", Json.str kind),
    ("detail", Json.str detail)
  ]

def checkDeclOverrides
    (env : Environment) (declName : Name) (cinfo : ConstantInfo) (modStr : String) :
    Array Json := Id.run do
  let mut out : Array Json := #[]
  if cinfo.isUnsafe then
    out := out.push (jsonViolation declName.toString modStr "unsafe" "declaration is unsafe")
  if cinfo.isPartial then
    out := out.push (jsonViolation declName.toString modStr "partial" "declaration is partial")
  if let .opaqueInfo _ := cinfo then
    out := out.push (jsonViolation declName.toString modStr "opaque" "declaration is opaque or partial-compiled")
  if let some impl := Lean.Compiler.getImplementedBy? env declName then
    out := out.push (jsonViolation declName.toString modStr "implemented_by" s!"overridden via @[implemented_by {{impl}}]")
  if Lean.isExtern env declName then
    out := out.push (jsonViolation declName.toString modStr "extern" "overridden via @[extern]")
  if Lean.Compiler.hasCSimpAttribute env declName then
    out := out.push (jsonViolation declName.toString modStr "csimp" "marked with @[csimp]")
  return out

def runAudit (env : Environment) (localLibReal : System.FilePath) : IO (Bool × Json) := do
  let projectMods ← collectProjectModules env localLibReal
  let mut passed := true
  let mut symbolJson : Array Json := #[]
  let mut violations : Array Json := #[]
  let mut execRoots : Array Name := #[]

  for spec in rootSpecs do
    match env.find? spec.name with
    | none =>
      passed := false
      violations := violations.push (jsonViolation spec.name.toString "<missing>" "missing_symbol" "required symbol missing from environment")
      symbolJson := symbolJson.push <| Json.mkObj [
        ("name", Json.str spec.name.toString),
        ("kind", Json.str spec.kind),
        ("axioms", Json.arr #[]),
        ("disallowed_axioms", Json.arr #[Json.str "<missing>"])
      ]
    | some cinfo =>
      let modOpt := moduleNameOf env spec.name
      let modStr := modOpt.map Name.toString |>.getD "<unknown>"
      if modOpt != some spec.expectedModule then
        passed := false
        violations := violations.push (jsonViolation spec.name.toString modStr "wrong_module" s!"expected module {{spec.expectedModule}}, got {{modStr}}")
      if spec.checkComputable then
        execRoots := execRoots.push spec.name
      let ctx : Core.Context := {{ fileName := "<audit>", fileMap := FileMap.ofString "" }}
      let axioms ← Core.CoreM.toIO' (Lean.collectAxioms spec.name) ctx {{ env := env }}
      let axiomNames := axioms.map Name.toString
      let disallowed := axioms.filter fun ax => !allowedAxioms.contains ax
      if !disallowed.isEmpty then
        passed := false
      symbolJson := symbolJson.push <| Json.mkObj [
        ("name", Json.str spec.name.toString),
        ("kind", Json.str (cinfoKind cinfo)),
        ("axioms", Json.arr (axiomNames.map Json.str)),
        ("disallowed_axioms", Json.arr (disallowed.map (Json.str ∘ Name.toString)))
      ]

  let execReachable := collectReachableProjectConsts env projectMods execRoots
  for declName in execReachable do
    if let some (.defnInfo _) := env.find? declName then
      if Lean.isNoncomputable env declName then
        passed := false
        let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
        violations := violations.push (jsonViolation declName.toString modStr "noncomputable" "executable definition is marked noncomputable")

  let allDecls := env.constants.fold (init := (#[] : Array (Name × ConstantInfo))) fun acc n c =>
    match moduleNameOf env n with
    | some modName => if projectMods.contains modName then acc.push (n, c) else acc
    | none => acc

  for (declName, cinfo) in allDecls do
    let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
    let declViolations := checkDeclOverrides env declName cinfo modStr
    if !declViolations.isEmpty then
      passed := false
      violations := violations ++ declViolations

  let report := Json.mkObj [
    ("schema_version", Json.num 1),
    ("target", Json.str "{target}"),
    ("lean_version", Json.str Lean.versionString),
    ("passed", Json.bool passed),
    ("allowed_axioms", Json.arr (allowedAxioms.map (Json.str ∘ Name.toString))),
    ("symbols", Json.arr symbolJson),
    ("violations", Json.arr violations)
  ]
  return (passed, report)

end BridgeAudit

unsafe def main : IO UInt32 := do
  let sysroot ← Lean.findSysroot
  let cwd ← IO.currentDir
  let localLib := cwd / ".lake" / "build" / "lib" / "lean"
  let localLibReal ← try IO.FS.realPath localLib catch _ => pure localLib
  Lean.initSearchPath sysroot [localLib]
  Lean.enableInitializersExecution
  let env ← Lean.importModules #[{{ module := `Generated.Goals }}, {{ module := `Proofs.{target} }}] {{}} (loadExts := true)
  let (passed, report) ← BridgeAudit.runAudit env localLibReal
  let out ← IO.getStdout
  out.putStrLn report.compress
  out.flush
  return if passed then 0 else 2
"#
    )
}

fn render_placeholder_expr(
    type_map: &BTreeMap<&str, &IrTypeDef>,
    ty_ref: &IrTypeRef,
    depth: usize,
) -> String {
    if depth > type_map.len() + 1 {
        return "sorry".to_owned();
    }
    match ty_ref {
        IrTypeRef::Primitive(IrPrimitive::Bool) => "false".to_owned(),
        IrTypeRef::Primitive(
            IrPrimitive::U8 | IrPrimitive::U16 | IrPrimitive::U32 | IrPrimitive::U64,
        ) => "0".to_owned(),
        IrTypeRef::Model(name) => {
            let Some(def) = type_map.get(name.as_str()) else {
                return "sorry".to_owned();
            };
            match &def.kind {
                IrTypeKind::Struct { fields } => {
                    let assigns: Vec<String> = fields
                        .iter()
                        .map(|f| {
                            format!(
                                "{} := {}",
                                f.name,
                                render_placeholder_expr(type_map, &f.ty, depth + 1)
                            )
                        })
                        .collect();
                    format!("{{ {} }}", assigns.join(", "))
                }
                IrTypeKind::Enum { variants } => {
                    let Some(first) = variants.first() else {
                        return "sorry".to_owned();
                    };
                    match &first.payload {
                        None => format!("_root_.Spec.{name}.{}", first.name),
                        Some(payload_ty) => format!(
                            "(_root_.Spec.{name}.{} {})",
                            first.name,
                            render_placeholder_expr(type_map, payload_ty, depth + 1)
                        ),
                    }
                }
            }
        }
    }
}

fn render_models_scaffold(ir: &IrDocument) -> String {
    let target = &ir.target_id;
    let state = &ir.transition.state_type;
    let event = &ir.transition.event_type;
    let err = &ir.transition.error_type;
    let trans = &ir.transition.name;
    let type_map: BTreeMap<&str, &IrTypeDef> =
        ir.types.iter().map(|t| (t.name.as_str(), t)).collect();
    // Avoid `sorry` in nullary `def initial` so compiled native `audit` does not panic at C startup
    // while `inv`, `<trans>`, `post`, `init_ok`, and `step_ok` still fail Audit with `sorryAx`.
    let initial_expr = render_placeholder_expr(&type_map, &IrTypeRef::Model(state.clone()), 0);

    format!(
        "-- User-owned specification model for {target}.\n\
-- Replace all TODO placeholders and `sorry`s with your domain model matching the Rust target.\n\
import Generated.{target}\n\n\
namespace Spec\n\n\
def initial : {state} :=\n  \
  -- TODO: verify/replace with your domain's initial state (`inv initial = true`).\n  \
  {initial_expr}\n\n\
def inv (_s : {state}) : Bool :=\n  \
  -- TODO: define the boolean state invariant.\n  \
  sorry\n\n\
def {trans} (_s : {state}) (_e : {event}) : Except {err} {state} :=\n  \
  -- TODO: define the deterministic reference transition (`Step`).\n  \
  sorry\n\n\
def post (_s : {state}) (_e : {event}) (_r : Except {err} {state}) : Bool :=\n  \
  -- TODO: define the executable postcondition.\n  \
  sorry\n\n\
end Spec\n"
    )
}

fn render_proofs_scaffold(ir: &IrDocument) -> String {
    let target = &ir.target_id;
    format!(
        "-- User-owned formal proofs for {target}.\n\
-- Replace every `sorry` with kernel-checked proofs of `InitGoal` and `StepGoal`.\n\
import Generated.Goals\n\n\
namespace Spec\n\n\
theorem init_ok : InitGoal := by\n  \
  -- TODO: prove `inv initial = true`.\n  \
  sorry\n\n\
theorem step_ok : StepGoal := by\n  \
  -- TODO: prove invariant preservation and `post` for all valid `(s, e)`.\n  \
  sorry\n\n\
end Spec\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{extract_from_str, ExtractContext};
    use crate::ir::{
        IrEnumVariant, IrMappingRules, IrStructField, IrTransition, IR_SCHEMA_VERSION,
    };

    fn extract_vault() -> (IrDocument, String) {
        let src = r#"
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub core: Inner,
    pub UInt8: u8,
    pub extra_byte: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Inner {
    pub armed: bool,
    pub Inner: bool,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Arm,
    Disarm,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Locked(u16),
    InnerErr(Inner),
}

/// @lean_bridge transition
pub fn apply_event(s: State, _e: Event) -> Result<State, Error> {
    Ok(s)
}
"#;
        let ctx = ExtractContext {
            target_id: "Vault".to_owned(),
            crate_name: "vault_crate".to_owned(),
            module: "vault".to_owned(),
            source_rel_path: "src/vault.rs".to_owned(),
        };
        let ext = extract_from_str(src, &ctx).unwrap();
        (ext.ir, ext.ir_digest)
    }

    #[test]
    fn generates_deterministic_toposorted_modules_with_root_qualification_and_parameterization() {
        let (ir, digest) = extract_vault();
        let a = generate_lean_bundle(&ir, &digest).unwrap();
        let b = generate_lean_bundle(&ir, &digest).unwrap();
        assert_eq!(a, b);

        for file in a.managed_files.values() {
            let s = std::str::from_utf8(&file.content).unwrap();
            assert!(!s.contains('\r'));
            assert!(s.ends_with('\n'));
            assert!(
                s.starts_with("-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=")
            );
        }
        for scaffold in a.scaffold_files.values() {
            let s = std::str::from_utf8(&scaffold.content).unwrap();
            assert!(!s.contains("@lean-bridge:managed"));
            assert!(s.contains("sorry"));
        }

        let vault_lean =
            std::str::from_utf8(&a.managed_files["Generated/Vault.lean"].content).unwrap();
        // `Inner` must be emitted before `State` despite forward reference in source.
        let inner_pos = vault_lean.find("structure Inner where").unwrap();
        let state_pos = vault_lean.find("structure State where").unwrap();
        assert!(inner_pos < state_pos);
        // Earlier field `UInt8` shadows `UInt8` for `extra_byte`.
        assert!(vault_lean.contains("extra_byte : _root_.UInt8"));
        assert!(vault_lean.contains("| Locked (value : UInt16)"));
        assert!(vault_lean.contains("| InnerErr (value : Inner)"));
        assert!(vault_lean.contains("abbrev Step := State → Event → Except Error State"));

        let goals_lean =
            std::str::from_utf8(&a.managed_files["Generated/Goals.lean"].content).unwrap();
        assert!(goals_lean.contains("import Models.Vault"));
        assert!(goals_lean.contains("_root_.Spec.apply_event s e"));

        let audit_lean =
            std::str::from_utf8(&a.managed_files["Generated/Audit.lean"].content).unwrap();
        assert!(audit_lean.contains("import Proofs.Vault"));
        assert!(audit_lean.contains("`Proofs.Vault"));
        assert!(audit_lean.contains("`Models.Vault"));
        assert!(audit_lean.contains("`Spec.apply_event"));
        assert!(audit_lean.contains("(\"target\", Json.str \"Vault\")"));
        assert!(audit_lean.contains("System.FilePath.pathSeparator.toString"));

        let models_lean =
            std::str::from_utf8(&a.scaffold_files["Models/Vault.lean"].content).unwrap();
        assert!(models_lean.contains("def apply_event"));
        assert!(models_lean.contains(
            "{ core := { armed := false, Inner := false }, UInt8 := 0, extra_byte := 0 }"
        ));
    }

    #[test]
    fn rejects_invalid_cycles_unknown_refs_and_reserved_names() {
        let (mut ir, digest) = extract_vault();
        assert_eq!(
            generate_lean_bundle(&ir, "short").unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let mut cycle_ir = ir.clone();
        cycle_ir.types = vec![
            IrTypeDef {
                name: "State".to_owned(),
                kind: IrTypeKind::Struct {
                    fields: vec![IrStructField {
                        name: "next".to_owned(),
                        ty: IrTypeRef::Model("State".to_owned()),
                    }],
                },
            },
            IrTypeDef {
                name: "Event".to_owned(),
                kind: IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "Go".to_owned(),
                        payload: None,
                    }],
                },
            },
            IrTypeDef {
                name: "Error".to_owned(),
                kind: IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "Fail".to_owned(),
                        payload: None,
                    }],
                },
            },
        ];
        cycle_ir.transition = IrTransition {
            name: "step".to_owned(),
            state_type: "State".to_owned(),
            event_type: "Event".to_owned(),
            error_type: "Error".to_owned(),
        };
        assert_eq!(
            generate_lean_bundle(&cycle_ir, &digest)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        ir.transition.state_type = "MissingState".to_owned();
        assert_eq!(
            generate_lean_bundle(&ir, &digest).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let _ = (IR_SCHEMA_VERSION, IrMappingRules::mvp_v1(), IrPrimitive::U8);
    }
}
