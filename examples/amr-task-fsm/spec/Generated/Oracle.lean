-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=1e0e146817d85b24cbfc60d617f7327013295dc91a4029cdc5462e763c6853f5)
import Generated.Goals
import Lean.Data.Json

namespace BridgeOracle

open Lean

def expectedTarget : String := "AmrTask"
def expectedDigest : String := "1e0e146817d85b24cbfc60d617f7327013295dc91a4029cdc5462e763c6853f5"
def maxLineBytes : Nat := 1024 * 1024
def maxUInt64Nat : Nat := 18446744073709551615

def getStrField (pairs : List (String × Json)) (key : String) : Except String String := do
  match ← _root_.BridgeCodec.getField pairs key with
  | .str s => .ok s
  | _ => .error s!"field '{key}' must be a string"

def getNatField (pairs : List (String × Json)) (key : String) : Except String Nat := do
  match ← _root_.BridgeCodec.getField pairs key with
  | .num n =>
    if n.exponent == 0 && n.mantissa >= 0 && n.mantissa.toNat <= maxUInt64Nat then
      .ok n.mantissa.toNat
    else
      .error s!"field '{key}' must be an exact non-negative UInt64 integer"
  | _ => .error s!"field '{key}' must be a JSON number"

def stripOneNewline (s : String) : String :=
  let bs := s.toUTF8
  let n1 := if bs.size > 0 && bs[bs.size - 1]! == 0x0A then bs.size - 1 else bs.size
  let n2 := if n1 > 0 && bs[n1 - 1]! == 0x0D then n1 - 1 else n1
  if n2 == bs.size then s
  else String.fromUTF8! (bs.extract 0 n2)

inductive HandleAction where
  | respond (nextId : Option Nat) (payload : Json)
  | handshakeFailed (payload : Json) (diagnostic : String)

def handleLine (lastId : Option Nat) (line : String) : Except String HandleAction := do
  let root ← _root_.BridgeCodec.parseStrictJson line
  let obj ← match root with
    | .obj kvs => .ok kvs.toList
    | _ => .error "request must be a JSON object"
  let v ← getNatField obj "v"
  if v != 1 then throw s!"unsupported protocol version: {v}"
  let id ← getNatField obj "id"
  let op ← getStrField obj "op"
  match op with
  | "handshake" =>
    if lastId.isSome then throw "duplicate handshake"
    if id != 0 then throw s!"handshake id must be 0, got {id}"
    let _ ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "target", "ir_digest"]
    let target ← getStrField obj "target"
    let digest ← getStrField obj "ir_digest"
    let ok := target == expectedTarget && digest == expectedDigest
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("ok", Json.bool ok),
      ("target", Json.str expectedTarget),
      ("ir_digest", Json.str expectedDigest)
    ]
    if ok then
      .ok (.respond (some 0) resp)
    else
      .ok (.handshakeFailed resp s!"handshake mismatch: target={target} (expected {expectedTarget}), ir_digest={digest} (expected {expectedDigest})")
  | "validate" =>
    let prevId ← match lastId with
      | some p => .ok p
      | none => .error "handshake required before validate"
    if id <= prevId then
      throw s!"non-monotonic request id: {id} (previous {prevId})"
    let pairs ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "state"]
    let stateJson ← _root_.BridgeCodec.getField pairs "state"
    let s ← _root_.BridgeCodec.decodeType_State stateJson
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool (_root_.Spec.inv s))
    ]
    .ok (.respond (some id) resp)
  | "check" =>
    let prevId ← match lastId with
      | some p => .ok p
      | none => .error "handshake required before check"
    if id <= prevId then
      throw s!"non-monotonic request id: {id} (previous {prevId})"
    let pairs ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "state", "event", "actual"]
    let s ← _root_.BridgeCodec.decodeType_State (← _root_.BridgeCodec.getField pairs "state")
    let e ← _root_.BridgeCodec.decodeType_Event (← _root_.BridgeCodec.getField pairs "event")
    let actual ← _root_.BridgeCodec.decodeResult (← _root_.BridgeCodec.getField pairs "actual")
    let valid := _root_.Spec.inv s
    let expected := _root_.Spec.step s e
    let expectedValid := _root_.Spec.validResult expected
    let expectedPost := _root_.Spec.post s e expected
    let actualValid := _root_.Spec.validResult actual
    let postOk := _root_.Spec.post s e actual
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool valid),
      ("expected", _root_.BridgeCodec.encodeResult expected),
      ("expectedValid", Json.bool expectedValid),
      ("expectedPost", Json.bool expectedPost),
      ("actualValid", Json.bool actualValid),
      ("post", Json.bool postOk)
    ]
    .ok (.respond (some id) resp)
  | other => .error s!"unknown op: {other}"

end BridgeOracle

partial def loop (stdin stdout stderr : IO.FS.Stream) (lastId : Option Nat) : IO UInt32 := do
  let raw ← stdin.getLine
  if raw.isEmpty then
    return 0
  let line := BridgeOracle.stripOneNewline raw
  if line.toUTF8.size > BridgeOracle.maxLineBytes then
    stderr.putStrLn s!"oracle protocol error: request line exceeded {BridgeOracle.maxLineBytes} bytes"
    stderr.flush
    return 1
  match BridgeOracle.handleLine lastId line with
  | .ok (.respond nextId resp) =>
    stdout.putStrLn resp.compress
    stdout.flush
    loop stdin stdout stderr nextId
  | .ok (.handshakeFailed resp msg) =>
    stdout.putStrLn resp.compress
    stdout.flush
    stderr.putStrLn s!"oracle protocol error: {msg}"
    stderr.flush
    return 1
  | .error msg =>
    stderr.putStrLn s!"oracle protocol error: {msg}"
    stderr.flush
    return 1

def main : IO UInt32 := do
  loop (← IO.getStdin) (← IO.getStdout) (← IO.getStderr) none
