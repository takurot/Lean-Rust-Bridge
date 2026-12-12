import Lean
import Proofs.Counter

-- Kernel compile-time goal type checks (SPEC.md §5 item 2)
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
  kind : String
  checkComputable : Bool

def rootSpecs : Array RootSpec := #[
  { name := `Spec.init_ok,     kind := "theorem",    checkComputable := false },
  { name := `Spec.step_ok,     kind := "theorem",    checkComputable := false },
  { name := `Spec.initial,     kind := "definition", checkComputable := true },
  { name := `Spec.inv,         kind := "definition", checkComputable := true },
  { name := `Spec.step,        kind := "definition", checkComputable := true },
  { name := `Spec.post,        kind := "definition", checkComputable := true },
  { name := `Spec.validResult, kind := "definition", checkComputable := true },
  { name := `Spec.InitGoal,    kind := "prop",       checkComputable := false },
  { name := `Spec.StepGoal,    kind := "prop",       checkComputable := false }
]

def isStdlibModule (modName : Name) : Bool :=
  match modName.getRoot with
  | `Init | `Std | `Lean | `Lake => true
  | _ => false

def isProjectModule (modName : Name) : Bool :=
  !isStdlibModule modName && modName != `Generated.Audit && modName != `Generated.Oracle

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

def collectReachableProjectConsts (env : Environment) (roots : Array Name) : Array Name := Id.run do
  let mut visited : NameSet := {}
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
        if isProjectModule modName then
          result := result.push cur
      if let some cinfo := env.find? cur then
        let mut deps : NameSet := {}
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

def runAudit (env : Environment) : IO (Bool × Json) := do
  let mut passed := true
  let mut symbolJson : Array Json := #[]
  let mut violations : Array Json := #[]
  let mut existingRoots : Array Name := #[]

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
      existingRoots := existingRoots.push spec.name
      let ctx : Core.Context := { fileName := "<audit>", fileMap := FileMap.ofString "" }
      let axioms ← Core.CoreM.toIO' (Lean.collectAxioms spec.name) ctx { env := env }
      let axiomNames := axioms.map Name.toString
      let disallowed := axioms.filter fun ax => !allowedAxioms.contains ax
      if !disallowed.isEmpty then
        passed := false
      if spec.checkComputable && Lean.isNoncomputable env spec.name then
        passed := false
        let modStr := (moduleNameOf env spec.name).map Name.toString |>.getD "<unknown>"
        violations := violations.push (jsonViolation spec.name.toString modStr "noncomputable" "executable definition is marked noncomputable")
      symbolJson := symbolJson.push <| Json.mkObj [
        ("name", Json.str spec.name.toString),
        ("kind", Json.str (cinfoKind cinfo)),
        ("axioms", Json.arr (axiomNames.map Json.str)),
        ("disallowed_axioms", Json.arr (disallowed.map (Json.str ∘ Name.toString)))
      ]

  -- Inspect reachable constants from project modules
  let reachable := collectReachableProjectConsts env existingRoots
  for declName in reachable do
    let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
    if let some cinfo := env.find? declName then
      if cinfo.isUnsafe then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "unsafe" "declaration is unsafe")
      if cinfo.isPartial then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "partial" "declaration is partial")
      if let .opaqueInfo _ := cinfo then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "opaque" "declaration is opaque or partial-compiled")
      if let .defnInfo _ := cinfo then
        if Lean.isNoncomputable env declName then
          passed := false
          violations := violations.push (jsonViolation declName.toString modStr "noncomputable" "reachable definition is marked noncomputable")
    if let some impl := Lean.Compiler.getImplementedBy? env declName then
      passed := false
      violations := violations.push (jsonViolation declName.toString modStr "implemented_by" s!"overridden via @[implemented_by {impl}]")
    if Lean.isExtern env declName then
      passed := false
      violations := violations.push (jsonViolation declName.toString modStr "extern" "overridden via @[extern]")
    if Lean.Compiler.hasCSimpAttribute env declName then
      passed := false
      violations := violations.push (jsonViolation declName.toString modStr "csimp" "marked with @[csimp]")

  -- Also scan ALL declarations in imported project modules so unreferenced @[csimp] / unsafe / partial / overrides cannot hide
  let allDecls := env.constants.fold (init := (#[] : Array (Name × ConstantInfo))) fun acc n c =>
    match moduleNameOf env n with
    | some modName => if isProjectModule modName then acc.push (n, c) else acc
    | none => acc

  let reachableSet : NameSet := reachable.foldl (init := {}) fun s n => s.insert n
  for (declName, cinfo) in allDecls do
    let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
    if Lean.Compiler.hasCSimpAttribute env declName && !reachableSet.contains declName then
      passed := false
      violations := violations.push (jsonViolation declName.toString modStr "csimp" "unreferenced @[csimp] theorem in project module")
    if !reachableSet.contains declName then
      if let some impl := Lean.Compiler.getImplementedBy? env declName then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "implemented_by" s!"overridden via @[implemented_by {impl}]")
      if Lean.isExtern env declName then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "extern" "overridden via @[extern]")
      if cinfo.isUnsafe then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "unsafe" "unsafe declaration in project module")
      if cinfo.isPartial then
        passed := false
        violations := violations.push (jsonViolation declName.toString modStr "partial" "partial declaration in project module")

  let report := Json.mkObj [
    ("schema_version", Json.num 1),
    ("target", Json.str "Counter"),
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
  Lean.initSearchPath sysroot [localLib]
  Lean.enableInitializersExecution
  let env ← Lean.importModules #[{ module := `Proofs.Counter }] {} (loadExts := true)
  let (passed, report) ← BridgeAudit.runAudit env
  let out ← IO.getStdout
  out.putStrLn report.compress
  out.flush
  return if passed then 0 else 2
