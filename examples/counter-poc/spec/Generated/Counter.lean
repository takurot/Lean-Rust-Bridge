namespace Spec

structure State where
  count : UInt8
  deriving Repr, DecidableEq

inductive Event where
  | Inc
  | Dec
  deriving Repr, DecidableEq

inductive Error where
  | Full
  | Empty
  deriving Repr, DecidableEq

abbrev Step := State → Event → Except Error State

end Spec
