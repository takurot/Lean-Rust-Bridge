open Lean Elab Command

namespace LeanBridgeTranspile

private def checkedType (type : Expr) : Except String String :=
  if type.isConstOf ``UInt8 then .ok "u8"
  else if type.isConstOf ``Bool then .ok "bool"
  else .error s!"unsupported concrete type: {type}"

private def node (op : String) (args : List Json) : Json :=
  Json.mkObj [("op", toJson op), ("args", toJson args)]

private def natLiteral (e : Expr) : Option Nat := do
  if let some n := e.rawNatLit? then return n
  guard (e.getAppFn.isConstOf ``OfNat.ofNat)
  let #[ty, value, inst] := e.getAppArgs | none
  guard (ty.consumeMData.isConstOf ``Nat && inst.getAppFn.isConstOf ``instOfNatNat)
  let #[index] := inst.getAppArgs | none
  let n ← value.rawNatLit?
  guard (index.rawNatLit? == some n)
  return n

private def expression (fuel : Nat) (depth : Nat) (e : Expr) : Except String Json := do
  let fuel + 1 := fuel | throw "expression nesting limit exceeded"
  match e with
  | .mdata _ e => expression fuel depth e
  | .bvar idx =>
    if idx < depth then return node "arg" [toJson (depth - idx - 1)]
    throw "unexpected open variable"
  | _ =>
    let .const name _ := e.getAppFn | throw s!"unsupported expression: {e}"
    let args := e.getAppArgs
    if name == ``UInt8.ofNat then
      if let #[value] := args then
        if let some n := natLiteral value then return node "byte" [toJson (n % 256)]
      throw "UInt8.ofNat requires a Nat literal"
    let (op, arity, offset) ←
      match name with
      | ``UInt8.add => pure ("add", 2, 0)
      | ``UInt8.sub => pure ("sub", 2, 0)
      | ``UInt8.mul => pure ("mul", 2, 0)
      | ``Bool.and => pure ("and", 2, 0)
      | ``Bool.or => pure ("or", 2, 0)
      | ``Bool.not => pure ("not", 1, 0)
      | ``Bool.true => pure ("true", 0, 0)
      | ``Bool.false => pure ("false", 0, 0)
      | ``cond =>
        let some type := args[0]? | throw "conditional needs a result type"
        let _ ← checkedType type
        pure ("if", 3, 1)
      | _ => throw s!"unsupported elaborated constant: {name}"
    if args.size != arity + offset then
      throw s!"unsupported argument count for {name}"
    let children ← (args.toList.drop offset).mapM (expression fuel depth)
    return node op children

private def readFunction
    (value type : Expr) (arguments : Array String := #[]) : Except String Json := do
  match value, type with
  | .lam _ arg body .default, .forallE _ argType result .default =>
    if arguments.size >= 4 then throw "at most four arguments are supported"
    let ty ← checkedType arg
    if ty != (← checkedType argType) then throw "argument type mismatch"
    readFunction body result (arguments.push ty)
  | value, type =>
    let result ← checkedType type
    let body ← expression 60 arguments.size value
    return Json.mkObj [("arguments", toJson arguments), ("result", toJson result), ("body", body)]

def extract (name : Name) : CommandElabM Unit := do
  let env ← getEnv
  let some (.defnInfo info) := env.find? name
    | throwError "expected a public Lean definition for {name}"
  if info.safety != .safe || !info.levelParams.isEmpty ||
      isExtern env name || (Compiler.getImplementedBy? env name).isSome then
    throwError "definition must be safe, monomorphic and free of execution overrides"
  match readFunction info.value info.type with
  | .error reason => throwError "{reason}"
  | .ok data => liftIO <| IO.println ("LEAN_BRIDGE_IR " ++ data.compress)

end LeanBridgeTranspile
