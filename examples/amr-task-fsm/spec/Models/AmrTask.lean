import Generated.AmrTask

namespace Spec

def initial : State :=
  { phase := .Idle, priority := 0 }

def inv (s : State) : Bool :=
  s.priority <= 9

def step : Step
  | s, e =>
    let next : Except Error Phase :=
      match s.phase, e with
      | .Completed, _ | .Failed, _ | .Cancelled, _ => .error Error.TerminalTask
      | .Assigned, .Assign | .Executing, .Assign | .Paused, .Assign => .error Error.AlreadyActive
      | .Idle, .Assign => .ok Phase.Assigned
      | .Assigned, .Start => .ok Phase.Executing
      | .Executing, .Pause => .ok Phase.Paused
      | .Paused, .Resume => .ok Phase.Executing
      | .Executing, .Complete => .ok Phase.Completed
      | .Executing, .Fail | .Paused, .Fail => .ok Phase.Failed
      | .Assigned, .Cancel | .Executing, .Cancel | .Paused, .Cancel => .ok Phase.Cancelled
      | _, _ => .error Error.InvalidTransition
    next.map fun phase => { s with phase := phase }

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  match r with
  | .ok t =>
    t.priority == s.priority &&
      match s.phase, e, t.phase with
      | .Idle, .Assign, .Assigned
      | .Assigned, .Start, .Executing
      | .Executing, .Pause, .Paused
      | .Paused, .Resume, .Executing
      | .Executing, .Complete, .Completed
      | .Executing, .Fail, .Failed | .Paused, .Fail, .Failed
      | .Assigned, .Cancel, .Cancelled | .Executing, .Cancel, .Cancelled
      | .Paused, .Cancel, .Cancelled => true
      | _, _, _ => false
  | .error err =>
    match s.phase, e, err with
    | .Completed, _, .TerminalTask | .Failed, _, .TerminalTask | .Cancelled, _, .TerminalTask
    | .Assigned, .Assign, .AlreadyActive | .Executing, .Assign, .AlreadyActive
    | .Paused, .Assign, .AlreadyActive => true
    | .Completed, _, _ | .Failed, _, _ | .Cancelled, _, _
    | .Assigned, .Assign, _ | .Executing, .Assign, _ | .Paused, .Assign, _
    | .Idle, .Assign, _ | .Assigned, .Start, _ | .Executing, .Pause, _
    | .Paused, .Resume, _ | .Executing, .Complete, _
    | .Executing, .Fail, _ | .Paused, .Fail, _
    | .Assigned, .Cancel, _ | .Executing, .Cancel, _ | .Paused, .Cancel, _ => false
    | _, _, .InvalidTransition => true
    | _, _, _ => false

end Spec
