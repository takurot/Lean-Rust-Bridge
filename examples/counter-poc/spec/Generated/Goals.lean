import Models.Counter

namespace Spec

def validResult (r : Except Error State) : Bool :=
  match r with
  | .ok t    => inv t
  | .error _ => true

def InitGoal : Prop := inv initial = true

def StepGoal : Prop :=
  ∀ (s : State) (e : Event), inv s = true →
    validResult (step s e) = true ∧ post s e (step s e) = true

end Spec
