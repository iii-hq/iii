import Identity

/-! Asks the model what the real engine said of who may serve what: see `identity.trace`, and who
writes it, in `engine/src/identity.rs`. -/

open Identity

def step (mesh : Mesh) : List Nat → Option Mesh
  | [0, space, worker, token, limited, more] =>
    some (mesh.issue ⟨⟨space, worker⟩, token, limited == 1, if more < 6 then [more] else []⟩)
  | [1, space, worker] => some (mesh.revoke ⟨space, worker⟩)
  | [2, token, space, first, rest] => some (mesh.serve (mesh.who token) ⟨space, first, rest⟩)
  | _ => none

/-- Which of all ids the connection with this token may serve, a bit for each. -/
def mayServe (mesh : Mesh) (token : Nat) : Nat :=
  (List.range 24).foldl (init := 0) fun all id =>
    let may := mesh.may (mesh.who token) ⟨id / 12, id / 2 % 6, id % 2⟩
    if may then all + 2 ^ id else all

def main (args : List String) : IO UInt32 := do
  let mut mesh := Mesh.empty
  let mut line := 0
  for text in ← IO.FS.lines args.head! do
    line := line + 1
    let parts := text.splitOn " "
    let (what, length) := match parts.head! with
      | "issue" => (0, 5)
      | "revoke" => (1, 2)
      | _ => (2, 4)
    let some numbers := parts.tail.mapM String.toNat? | throw (.userError s!"line {line}: {text}")
    let some next := step mesh (what :: numbers.take length)
      | throw (.userError s!"line {line}: {text}")
    mesh := next
    let says := (List.range 8).map (mayServe mesh)
    if says != numbers.drop length then
      IO.eprintln s!"line {line}: the engine says\n  {text}\nand the proven model\n  {says}"
      return 1
  if line < 1000 then throw (.userError "that is no trace")
  IO.println s!"the engine says who serves what as the proven model does, {line} steps long"
  return 0
