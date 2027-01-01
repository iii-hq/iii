import Effects

/-! Asks the model what the real evaluator said: see `effects.trace`, and who writes it, in
`crates/iii-fx-policy/tests/proofs.rs`. -/

open Effects

abbrev Read := Except String

def number (text : String) : Read Nat :=
  match text.toNat? with
  | some number => pure number
  | none => throw s!"'{text}' is no number"

def list (one : String → Read α) (text : String) : Read (List α) :=
  if text == "-" then pure [] else (text.splitOn "+").mapM one

def grant (one : String → Read α) (text : String) : Read (Grant α) :=
  if text == "-" then pure .none else if text == "*" then pure .all else .named <$> list one text

def effect (text : String) : Read Effect := do
  match text.splitOn "_" with
  | [worker, type] => pure ⟨← number worker, ← number type⟩
  | _ => throw s!"'{text}' is no effect"

def selector (text : String) : Read Selector :=
  if text.contains '_' then .resource <$> effect text else .worker <$> number text

def effectSet (text : String) : Read EffectSet := do
  match text.splitOn ":" with
  | [grade, read, write, delete, io, connects, unknown] =>
    pure {
      grade := ← number grade
      read := ← grant selector read
      write := ← grant selector write
      delete := ← grant selector delete
      io := io == "1"
      connects := ← grant number connects
      unknown := ← grant number unknown }
  | _ => throw s!"'{text}' is no effect set"

def call (text : String) : Read Call := do
  match text.splitOn ":" with
  | [read, write, delete, connects, unnamed, io, grade, unknown] =>
    pure {
      target := 0
      read := ← list effect read
      write := ← list effect write
      delete := ← list effect delete
      connects := ← list number connects
      unnamed := unnamed == "1"
      io := io == "1"
      grade := ← number grade
      unknown := ← list number unknown }
  | _ => throw s!"'{text}' is no call"

def main (args : List String) : IO UInt32 := do
  let mut line := 0
  for text in ← IO.FS.lines args.head! do
    line := line + 1
    let [said, call_, path] := text.splitOn " " | throw (.userError s!"line {line}: {text}")
    let model : Read Bool := do
      let path ← (path.splitOn "/").mapM fun scope => (scope.splitOn ",").mapM effectSet
      pure (allowed path (← call call_))
    match model with
    | .error wrong => throw (.userError s!"line {line}: {wrong}")
    | .ok model =>
      if model != (said == "allowed") then
        IO.eprintln s!"line {line}: the evaluator says '{said}', and the proven model does not\n  {text}"
        return 1
  if line < 1000 then throw (.userError "that is no trace")
  IO.println s!"the evaluator says what the proven model says, for {line} calls"
  return 0
