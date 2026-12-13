-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=3ce3ed2a1b1fdb0e30825e89c083baa1066f283f865dd0c7f333fc77f7587d62)

import Models.Counter

namespace Spec

def validResult (r : Except _root_.Spec.Error _root_.Spec.State) : Bool :=
  match r with
  | .ok t    => _root_.Spec.inv t
  | .error _ => true

def InitGoal : Prop := _root_.Spec.inv _root_.Spec.initial = true

def StepGoal : Prop :=
  ∀ (s : _root_.Spec.State) (e : _root_.Spec.Event), _root_.Spec.inv s = true →
    _root_.Spec.validResult (_root_.Spec.step s e) = true ∧ _root_.Spec.post s e (_root_.Spec.step s e) = true

end Spec
