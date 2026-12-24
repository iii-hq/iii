import Lean.Elab.Term

/-!
# Names

The name of a resource or of a Function, such as `state:Entry`, as its Unicode code points.
`name! "state:Entry"` writes one. It is not a `String`, because each proof that is checked holds
all that it uses, and the UTF-8 of `String` is large.
-/

namespace Iii

inductive Name where
  | nil
  | cons (point : Nat) (rest : Name)
  deriving DecidableEq

open Lean Elab Term in
elab "name! " text:str : term => do
  let points := text.getString.toList.map fun c => mkRawNatLit c.toNat
  return points.foldr (mkApp2 (mkConst ``Name.cons)) (mkConst ``Name.nil)

end Iii
