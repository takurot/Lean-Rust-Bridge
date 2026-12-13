-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=3ce3ed2a1b1fdb0e30825e89c083baa1066f283f865dd0c7f333fc77f7587d62)

import Lean
import Generated.Goals
import Proofs.Counter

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
  { name := `Spec.init_ok,     expectedModule := `Proofs.Counter,  kind := "theorem",    checkComputable := false },
  { name := `Spec.step_ok,     expectedModule := `Proofs.Counter,  kind := "theorem",    checkComputable := false },
  { name := `Spec.initial,     expectedModule := `Models.Counter,  kind := "definition", checkComputable := true },
  { name := `Spec.inv,         expectedModule := `Models.Counter,  kind := "definition", checkComputable := true },
  { name := `Spec.step,     expectedModule := `Models.Counter,  kind := "definition", checkComputable := true },
  { name := `Spec.post,        expectedModule := `Models.Counter,  kind := "definition", checkComputable := true },
  { name := `Spec.validResult, expectedModule := `Generated.Goals, kind := "definition", checkComputable := true },
  { name := `Spec.InitGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false },
  { name := `Spec.StepGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false }
]

def collectProjectModules (env : Environment) (localLibReal : System.FilePath) : IO NameSet := do
  let sep := System.FilePath.pathSeparator.toString
  let rawPrefix := localLibReal.toString
  let prefixStr := if rawPrefix.endsWith sep then rawPrefix else rawPrefix ++ sep
  let mut mods : NameSet := {}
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
        if projectMods.contains modName then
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
    out := out.push (jsonViolation declName.toString modStr "implemented_by" s!"overridden via @[implemented_by {impl}]")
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
        violations := violations.push (jsonViolation spec.name.toString modStr "wrong_module" s!"expected module {spec.expectedModule}, got {modStr}")
      if spec.checkComputable then
        execRoots := execRoots.push spec.name
      let ctx : Core.Context := { fileName := "<audit>", fileMap := FileMap.ofString "" }
      let axioms ← Core.CoreM.toIO' (Lean.collectAxioms spec.name) ctx { env := env }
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
  let localLibReal ← try IO.FS.realPath localLib catch _ => pure localLib
  Lean.initSearchPath sysroot [localLib]
  Lean.enableInitializersExecution
  let env ← Lean.importModules #[{ module := `Generated.Goals }, { module := `Proofs.Counter }] {} (loadExts := true)
  let (passed, report) ← BridgeAudit.runAudit env localLibReal
  let out ← IO.getStdout
  out.putStrLn report.compress
  out.flush
  return if passed then 0 else 2
