import Iii

/-!
# Three small handlers

`stock::count` reads one entry: a second call changes nothing and tells nobody. `stock::adjust`
adds one to it, so it is not safe to try again: `adjust_twice` is the proof of that. `stock::clear`
removes it. What can be proved of them is in `count_proven`, `adjust_proven` and `clear_proven`, and
iii is tested with them.
-/

namespace Stock

open Iii

abbrev kinds : Kinds where
  Place := Nat
  same := inferInstance
  Value := Nat
  Result := Unit
  Query := Empty
  Found := nofun
  Finds := nofun
  Stamp := Unit
  Message := Empty
  Heard := Unit

def count : Handler where
  id := name! "stock::count"
  Setting := PUnit
  kinds _ := kinds
  Request _ := Nat
  Reply _ := Option (Option Nat)
  code _ place _ provider memory := some (provider (.read (name! "stock:Stock") place) memory)

/-- The same handler, as a run. -/
def reads (place : Nat) : Run (asks kinds) (Option (Option Nat)) :=
  .ask (.read (name! "stock:Stock") place) .done

/-- A read leaves the store as it was, whatever fails. -/
theorem stays {fails place before after asked}
    (real : Asked (world fails) (reads place) before asked after) : after = before := by
  cases real with
  | stop => rfl
  | ask answers rest => cases answers <;> cases rest <;> rfl

theorem count_proven : Proven count [.read (name! "stock:Stock")] [.retry, .silent] := by
  refine ⟨⟨⟨⟩, ⟨(0 : Nat)⟩⟩, fun _ place => ⟨reads place, fun _ _ _ => rfl, ?_, ?_⟩⟩
  · refine .ask ?_ fun _ => .done _
    intro effect touched
    cases touched with
    | head => exact .head _
    | tail _ none => cases none
  · intro law claimed
    cases claimed with
    | head =>
      intro fails s after tried
      left
      induction tried with
      | never => rfl
      | again _ real ih => rw [stays real]; exact ih
    | tail _ claimed => cases claimed with
      | tail _ none => cases none
      | head =>
        intro s one two reply again first second
        cases second with
        | ask answers rest => cases answers <;> cases rest <;> rfl

def more (held : Option Nat) : Unit × Option Nat := ((), some (held.getD 0 + 1))

def adjust : Handler where
  id := name! "stock::adjust"
  Setting := PUnit
  kinds _ := kinds
  Request _ := Nat
  Reply _ := Bool
  code _ place _ provider memory :=
    match provider (.update (name! "stock:Stock") place more) memory with
    | (answer, memory) => some (answer.isSome, memory)

/-- The same handler, as a run. -/
def adds (place : Nat) : Run (asks kinds) Bool :=
  .ask (.update (name! "stock:Stock") place more) fun answer => .done answer.isSome

/-- It reads and writes the stock, and there is no law to state. -/
theorem adjust_proven :
    Proven adjust [.read (name! "stock:Stock"), .write (name! "stock:Stock")] [] := by
  refine ⟨⟨⟨⟩, ⟨(0 : Nat)⟩⟩, fun _ place => ⟨adds place, fun _ _ _ => rfl, ?_, ?_⟩⟩
  · refine .ask ?_ fun _ => .done _
    intro effect touched
    cases touched with
    | head => exact .head _
    | tail _ touched => cases touched with
      | head => exact .tail _ (.head _)
      | tail _ none => cases none
  · intro law claimed; cases claimed

def clear : Handler where
  id := name! "stock::clear"
  Setting := PUnit
  kinds _ := kinds
  Request _ := Nat
  Reply _ := Bool
  code _ place _ provider memory :=
    match provider (.delete (name! "stock:Stock") place) memory with
    | (answer, memory) => some (answer.isSome, memory)

/-- The same handler, as a run. -/
def clears (place : Nat) : Run (asks kinds) Bool :=
  .ask (.delete (name! "stock:Stock") place) fun answer => .done answer.isSome

/-- It removes the entry, which a write can not. To remove it twice is to remove it once. -/
theorem clear_proven :
    Proven clear [.read (name! "stock:Stock"), .delete (name! "stock:Stock")] [.retry] := by
  refine ⟨⟨⟨⟩, ⟨(0 : Nat)⟩⟩, fun _ place => ⟨clears place, fun _ _ _ => rfl, ?_, ?_⟩⟩
  · refine .ask ?_ fun _ => .done _
    intro effect touched
    cases touched with
    | head => exact .head _
    | tail _ touched => cases touched with
      | head => exact .tail _ (.head _)
      | tail _ none => cases none
  · intro law claimed
    cases claimed with
    | tail _ none => cases none
    | head =>
      intro fails s after tried
      have either : after.held = s.held ∨
          after.held = (s.put (name! "stock:Stock") place none).held := by
        induction tried with
        | never => exact .inl rfl
        | again _ real ih =>
          cases real with
          | stop => exact ih
          | ask answers rest =>
            cases answers with
            | delete => cases rest <;> exact .inr (Store.put_again ih)
            | undeleted => cases rest <;> exact ih
            | deletedUnheard => cases rest <;> exact .inr (Store.put_again ih)
      rcases either with same | same
      · exact .inl same
      · exact .inr ⟨_, _, .ask (.delete ()) (.done _ _), same⟩

/-- **Not safe to try again:** two tries can count two. -/
theorem adjust_twice : ¬ Law.retry.Holds (adds 0) := by
  intro law
  let zero : Store kinds := ⟨fun _ _ => none, []⟩
  let one := zero.write (name! "stock:Stock") 0 (more (zero.held (name! "stock:Stock") 0)).2
  let two := one.write (name! "stock:Stock") 0 (more (one.held (name! "stock:Stock") 0)).2
  have real : ∀ s : Store kinds, Asked (world ⟨False, True⟩) (adds 0) s
      [.update (name! "stock:Stock") 0 more]
      (s.write (name! "stock:Stock") 0 (more (s.held (name! "stock:Stock") 0)).2) :=
    fun s => .ask (.lost trivial) (.stop _ _)
  have tried : Tried ⟨False, True⟩ (adds 0) zero two :=
    .again (.again (.never _) (real zero)) (real one)
  have two_held : two.held (name! "stock:Stock") 0 = some 2 := by
    simp [two, one, zero, more, Store.write, Store.put]
  rcases law _ _ _ tried with same | ⟨after, _, ends, same⟩
  · rw [same] at two_held; cases two_held
  · cases ends with
    | ask answers rest =>
      cases answers with
      | update =>
        cases rest
        rw [same] at two_held
        simp [zero, more, Store.write, Store.put] at two_held
      | away no => exact no.elim
      | lost no => exact no.elim

/-- What is held at each place, with another value at one of them. -/
def put (memory : Nat → Option Nat) (place : Nat) (value : Option Nat) : Nat → Option Nat :=
  fun p => if p = place then value else memory p

/-- A store of the stock. -/
def shelf : Keeper where
  entity := name! "stock:Stock"
  Setting := PUnit
  kinds _ := kinds
  Memory _ := Nat → Option Nat
  start _ _ := none
  code _
    | .read _ place, memory => some (some (memory place), memory)
    | .scan _ query, _ => nomatch query
    | .update _ place step, memory => some (some ((step (memory place)).1, ()),
        put memory place ((step (memory place)).2.or (memory place)))
    | .delete _ place, memory => some (some (memory place, ()), put memory place none)
    | .call _ message, _ => nomatch message

theorem shelf_keeps : Keeps shelf := by
  refine ⟨⟨⟨⟩, ⟨(0 : Nat)⟩, ⟨(0 : Nat)⟩⟩, fun _ => ⟨fun _ => True, fun memory => memory, trivial,
    fun _ => rfl, fun question memory about _ => ?_⟩⟩
  cases question with
  | scan _ query => exact nomatch query
  | call _ message => exact nomatch message
  | read entity place =>
    obtain rfl : entity = name! "stock:Stock" := Option.some.inj about
    exact ⟨_, _, rfl, trivial, fun _ => .of_read⟩
  | update entity place step =>
    obtain rfl : entity = name! "stock:Stock" := Option.some.inj about
    exact ⟨_, _, rfl, trivial, fun _ => Answers.of_update (k := kinds) (held := memory) (step := step)
      (after := put memory place ((step (memory place)).2.or (memory place)))
      () rfl fun _ => rfl⟩
  | delete entity place =>
    obtain rfl : entity = name! "stock:Stock" := Option.some.inj about
    exact ⟨_, _, rfl, trivial, fun _ => Answers.of_delete (k := kinds) (held := memory)
      (after := put memory place none) () fun _ => rfl⟩

/-- `stock::count` on that shelf: nothing of its store is assumed. The other two do not say this. -/
theorem count_stands : Stands count shelf := ⟨shelf_keeps, fun _ => ⟨⟨⟩, rfl⟩⟩

end Stock
