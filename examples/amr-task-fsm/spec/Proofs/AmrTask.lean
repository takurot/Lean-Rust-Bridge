import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨phase, priority⟩
  simp only [inv] at hs
  cases phase <;> cases e <;> simp [step, validResult, post, Except.map, inv, hs]

end Spec
