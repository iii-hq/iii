/-!
# What allows a call

The rule of `crates/iii-fx-policy/src/evaluate.rs`: a call passes a path of scopes, each with its
effect sets, or the engine refuses it before anything runs.

`allowed` is that code, step by step. `rule` is what it must say, written so that a person can read
it. Below, they are proved to be the same, and then what follows from the rule is proved of it.

The names are numbers here. `tests/proofs.rs` of that crate runs the real code on every call of a
small world and writes down what it says, and `Check.lean` asks `allowed` about each of them.
-/

namespace Effects

/-- `"all"`, a list of names, or a key that was left out. -/
inductive Grant (α : Type) where
  | none
  | all
  | named (items : List α)

def Grant.admits (grant : Grant α) (is : α → Bool) : Bool :=
  match grant with
  | .none => false
  | .all => true
  | .named items => items.any is

def Grant.isAll : Grant α → Bool
  | .all => true
  | _ => false

/-- A resource type of a worker. -/
structure Effect where
  worker : Nat
  type : Nat
deriving DecidableEq

/-- Every resource of a worker, or one type of them. -/
inductive Selector where
  | worker (worker : Nat)
  | resource (effect : Effect)
deriving DecidableEq

def Selector.is (selector : Selector) (effect : Effect) : Bool :=
  match selector with
  | .worker every => every == effect.worker
  | .resource one => one == effect

structure EffectSet where
  /-- 1 `self-declared`, 2 `declared`, 3 `confirmed`, 4 `enforced`, 5 `proven`. -/
  grade : Nat
  read : Grant Selector
  write : Grant Selector
  delete : Grant Selector
  io : Bool
  connects : Grant Nat
  unknown : Grant Nat

inductive Level where
  | read
  | write
  | delete

def EffectSet.covers (set : EffectSet) (level : Level) (effect : Effect) : Bool :=
  let on (grant : Grant Selector) := grant.admits (·.is effect)
  match level with
  | .read => on set.read || on set.write || on set.delete
  | .write => on set.write || on set.delete
  | .delete => on set.delete

/-- A list of connections needs `confirmed` at least: that there is no other one is part of it. -/
def EffectSet.connectionGrade (set : EffectSet) : Nat :=
  if set.connects.isAll then set.grade else max set.grade 3

/-- What a call does, itself and through every function it leads to. -/
structure Call where
  target : Nat
  read : List Effect
  write : List Effect
  delete : List Effect
  connects : List Nat
  /-- There are connections that nobody gave a name. -/
  unnamed : Bool
  io : Bool
  /-- 0 `unknown`, and then as in an effect set. -/
  grade : Nat
  /-- The functions on the way of which nobody says what they do. -/
  unknown : List Nat

def Call.effects (call : Call) : Level → List Effect
  | .read => call.read
  | .write => call.write
  | .delete => call.delete

def Call.found (call : Call) : Nat :=
  if call.unknown.isEmpty then call.grade else 0

def Call.knowsConnections (call : Call) : Bool :=
  !call.connects.isEmpty || call.unnamed

def Call.hasKnownEffects (call : Call) : Bool :=
  !call.read.isEmpty || !call.write.isEmpty || !call.delete.isEmpty || call.knowsConnections
    || call.io

/-! ## The code -/

/-- The lowest requirement among the sets that `covers`. -/
def cheapest (sets : List EffectSet) (covers : EffectSet → Bool) (requires : EffectSet → Nat) :
    Option Nat :=
  sets.foldl
    (fun best set =>
      if covers set then
        match best with
        | some lowest => if requires set < lowest then some (requires set) else some lowest
        | none => some (requires set)
      else best)
    none

def met (required : Option Nat) (found : Nat) : Bool :=
  match required with
  | some grade => grade ≤ found
  | none => false

def inScope (sets : List EffectSet) (call : Call) : Bool :=
  let found := call.found
  let every (_ : EffectSet) := true
  let explicit := call.unknown.contains call.target
  let level (level : Level) :=
    (call.effects level).all fun effect => met (cheapest sets (·.covers level effect) (·.grade)) found
  call.unknown.all (fun function => sets.any (·.unknown.admits (· == function)))
    && level .read && level .write && level .delete
    && (!call.io || met (cheapest sets (·.io) (·.grade)) found)
    && call.connects.all (fun connection =>
        met (cheapest sets (·.connects.admits (· == connection)) (·.connectionGrade)) found)
    && (!call.unnamed || met (cheapest sets (·.connects.isAll) (·.grade)) found)
    && (call.hasKnownEffects || explicit || met (cheapest sets every (·.grade)) found)
    && (call.knowsConnections
        || (explicit && sets.any (fun set => set.connects.isAll && set.unknown.admits (· == call.target)))
        || met (cheapest sets (·.connects.isAll) (·.grade)) found
        || met (cheapest sets every (·.connectionGrade)) found)

def allowed (path : List (List EffectSet)) (call : Call) : Bool :=
  path.all (inScope · call)

/-! ## The rule -/

/-- One set of the scope allows `what`, and the call is known as well as that set asks for. -/
def Within (sets : List EffectSet) (call : Call) (what : EffectSet → Bool)
    (grade : EffectSet → Nat := (·.grade)) : Prop :=
  ∃ set ∈ sets, what set = true ∧ grade set ≤ call.found

structure Rule (sets : List EffectSet) (call : Call) : Prop where
  unknown : ∀ function ∈ call.unknown, ∃ set ∈ sets, set.unknown.admits (· == function) = true
  effects : ∀ level, ∀ effect ∈ call.effects level, Within sets call (·.covers level effect)
  io : call.io = true → Within sets call (·.io)
  connects : ∀ connection ∈ call.connects,
    Within sets call (·.connects.admits (· == connection)) (·.connectionGrade)
  unnamed : call.unnamed = true → Within sets call (·.connects.isAll)
  /-- That a call does nothing is something that somebody must vouch for, too. -/
  nothing : call.hasKnownEffects = false → call.target ∉ call.unknown →
    Within sets call (fun _ => true)
  /-- And so is that it connects nowhere, where not every connection is allowed. -/
  nowhere : call.knowsConnections = false →
    (call.target ∈ call.unknown ∧
      ∃ set ∈ sets, set.connects.isAll = true ∧ set.unknown.admits (· == call.target) = true)
    ∨ Within sets call (·.connects.isAll)
    ∨ Within sets call (fun _ => true) (·.connectionGrade)

/-! ## The code says what the rule says -/

theorem met_cheapest (sets : List EffectSet) (covers : EffectSet → Bool) (requires : EffectSet → Nat)
    (found : Nat) :
    met (cheapest sets covers requires) found = true
      ↔ ∃ set ∈ sets, covers set = true ∧ requires set ≤ found := by
  have step : ∀ (rest : List EffectSet) (best : Option Nat),
      met (rest.foldl
        (fun best set =>
          if covers set then
            match best with
            | some lowest => if requires set < lowest then some (requires set) else some lowest
            | none => some (requires set)
          else best) best) found = true
      ↔ met best found = true ∨ ∃ set ∈ rest, covers set = true ∧ requires set ≤ found := by
    intro rest
    induction rest with
    | nil => intro best; simp
    | cons set rest ih =>
      intro best
      rw [List.foldl_cons, ih]
      by_cases h : covers set = true
      · cases best with
        | none => simp [h, met]
        | some lowest =>
          by_cases less : requires set < lowest
          · simp only [h, less, met, if_true, decide_eq_true_eq, List.mem_cons, exists_eq_or_imp,
              true_and]
            constructor
            · rintro (a | b)
              · exact .inr (.inl a)
              · exact .inr (.inr b)
            · rintro (a | a | b)
              · exact .inl (by omega)
              · exact .inl a
              · exact .inr b
          · simp only [h, less, met, if_true, if_false, decide_eq_true_eq, List.mem_cons,
              exists_eq_or_imp, true_and]
            constructor
            · rintro (a | b)
              · exact .inl a
              · exact .inr (.inr b)
            · rintro (a | a | b)
              · exact .inl a
              · exact .inl (by omega)
              · exact .inr b
      · simp [h]
  simpa [met] using step sets none

theorem code_is_rule (sets : List EffectSet) (call : Call) :
    inScope sets call = true ↔ Rule sets call := by
  constructor
  · intro h
    simp only [inScope, Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true', List.all_eq_true,
      List.any_eq_true, met_cheapest, List.contains_iff_mem] at h
    obtain ⟨⟨⟨⟨⟨⟨⟨⟨unknown, read⟩, write⟩, delete⟩, io⟩, connects⟩, unnamed⟩, nothing⟩, nowhere⟩ := h
    refine ⟨unknown, ?_, ?_, connects, ?_, ?_, ?_⟩
    · intro level
      cases level
      · exact read
      · exact write
      · exact delete
    · intro yes
      rcases io with no | ok
      · simp [yes] at no
      · exact ok
    · intro yes
      rcases unnamed with no | ok
      · simp [yes] at no
      · exact ok
    · intro none notExplicit
      rcases nothing with (known | explicit) | ok
      · simp [none] at known
      · exact absurd explicit notExplicit
      · simpa [Within] using ok
    · intro none
      rcases nowhere with ((known | open_) | ok) | ok
      · simp [none] at known
      · exact .inl open_
      · exact .inr (.inl ok)
      · exact .inr (.inr (by simpa [Within] using ok))
  · intro h
    simp only [inScope, Bool.and_eq_true, Bool.or_eq_true, Bool.not_eq_true', List.all_eq_true,
      List.any_eq_true, met_cheapest, List.contains_iff_mem]
    refine ⟨⟨⟨⟨⟨⟨⟨⟨h.unknown, h.effects .read⟩, h.effects .write⟩, h.effects .delete⟩, ?_⟩,
      h.connects⟩, ?_⟩, ?_⟩, ?_⟩
    · cases yes : call.io
      · exact .inl rfl
      · exact .inr (h.io yes)
    · cases yes : call.unnamed
      · exact .inl rfl
      · exact .inr (h.unnamed yes)
    · cases known : call.hasKnownEffects
      · by_cases explicit : call.target ∈ call.unknown
        · exact .inl (.inr explicit)
        · exact .inr (by simpa [Within] using h.nothing known explicit)
      · exact .inl (.inl rfl)
    · cases known : call.knowsConnections
      · rcases h.nowhere known with open_ | ok | ok
        · exact .inl (.inl (.inr open_))
        · exact .inl (.inr ok)
        · exact .inr (by simpa [Within] using ok)
      · exact .inl (.inl (.inl rfl))

theorem allowed_iff (path : List (List EffectSet)) (call : Call) :
    allowed path call = true ↔ ∀ sets ∈ path, Rule sets call := by
  simp [allowed, code_is_rule]

/-! ## What follows -/

/-- Nothing that an allowed call does is outside of any scope it runs under. -/
theorem nothing_is_outside (path : List (List EffectSet)) (call : Call)
    (ok : allowed path call = true) (sets : List EffectSet) (on : sets ∈ path) (level : Level)
    (effect : Effect) (does : effect ∈ call.effects level) :
    ∃ set ∈ sets, set.covers level effect = true ∧ set.grade ≤ call.found :=
  ((allowed_iff path call).mp ok sets on).effects level effect does

/-- A scope more never allows a call that was refused: a worker, a session or a sub-agent cannot
get rid of a limit by adding one. -/
theorem limits_add_up (path more : List (List EffectSet)) (call : Call) :
    allowed (path ++ more) call = (allowed path call && allowed more call) := by
  simp [allowed]

/-- In which order the limits came does not matter. -/
theorem order_does_not_matter (path more : List (List EffectSet)) (call : Call) :
    allowed (path ++ more) call = allowed (more ++ path) call := by
  simp [limits_add_up, Bool.and_comm]

/-- A call that reaches a function of which nobody says what it does passes only where a set names
that function, or all of them. -/
theorem the_unknown_is_refused (sets : List EffectSet) (path : List (List EffectSet)) (call : Call)
    (function : Nat) (reaches : function ∈ call.unknown) (on : sets ∈ path)
    (nobody : ∀ set ∈ sets, set.unknown.admits (· == function) = false) :
    allowed path call = false := by
  cases ok : allowed path call
  · rfl
  · obtain ⟨set, isIn, admits⟩ := ((allowed_iff path call).mp ok sets on).unknown function reaches
    rw [nobody set isIn] at admits
    cases admits

/-- A worker cannot pass by what it says of itself where a scope asks for more than its word. -/
theorem a_word_is_not_enough (sets : List EffectSet) (path : List (List EffectSet)) (call : Call)
    (on : sets ∈ path) (asks : ∀ set ∈ sets, 2 ≤ set.grade) (word : call.found ≤ 1)
    (level : Level) (effect : Effect) (does : effect ∈ call.effects level) :
    allowed path call = false := by
  cases ok : allowed path call
  · rfl
  · obtain ⟨set, isIn, _, grade⟩ := nothing_is_outside path call ok sets on level effect does
    have := asks set isIn
    omega

/-- A call that does less than an allowed one is allowed, when it is known at least as well. So
saying less is never needed to pass, and a change that only takes effects away breaks nobody. -/
theorem less_is_allowed (path : List (List EffectSet)) (more less : Call)
    (ok : allowed path more = true)
    (target : less.target = more.target) (unknown : less.unknown = more.unknown)
    (grade : more.grade ≤ less.grade)
    (effects : ∀ level, ∀ effect ∈ less.effects level, effect ∈ more.effects level)
    (connects : ∀ connection ∈ less.connects, connection ∈ more.connects)
    (unnamed : less.unnamed = true → more.unnamed = true)
    (io : less.io = true → more.io = true) :
    allowed path less = true := by
  rw [allowed_iff] at ok ⊢
  intro sets on
  have rule := ok sets on
  have found : more.found ≤ less.found := by
    simp only [Call.found, unknown]
    split <;> omega
  have better : ∀ {what : EffectSet → Bool} {by_ : EffectSet → Nat},
      Within sets more what by_ → Within sets less what by_ := by
    rintro what by_ ⟨set, isIn, covers, known⟩
    exact ⟨set, isIn, covers, Nat.le_trans known found⟩
  have any : ∀ {what : EffectSet → Bool}, Within sets more what → Within sets more (fun _ => true) := by
    rintro what ⟨set, isIn, _, known⟩
    exact ⟨set, isIn, rfl, known⟩
  have lower : ∀ set : EffectSet, set.grade ≤ set.connectionGrade := by
    intro set
    simp only [EffectSet.connectionGrade]
    split <;> omega
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [unknown]; exact rule.unknown
  · exact fun level effect does => better (rule.effects level effect (effects level effect does))
  · exact fun yes => better (rule.io (io yes))
  · exact fun connection does => better (rule.connects connection (connects connection does))
  · exact fun yes => better (rule.unnamed (unnamed yes))
  · intro _ notExplicit
    rw [target, unknown] at notExplicit
    apply better
    cases known : more.hasKnownEffects with
    | false => exact rule.nothing known notExplicit
    | true =>
      -- Something it does is covered, and the set that covers it is one.
      cases r : more.read with
      | cons effect _ => exact any (rule.effects .read effect (by simp [Call.effects, r]))
      | nil =>
      cases w : more.write with
      | cons effect _ => exact any (rule.effects .write effect (by simp [Call.effects, w]))
      | nil =>
      cases d : more.delete with
      | cons effect _ => exact any (rule.effects .delete effect (by simp [Call.effects, d]))
      | nil =>
      cases i : more.io with
      | true => exact any (rule.io i)
      | false =>
      cases u : more.unnamed with
      | true => exact any (rule.unnamed u)
      | false =>
      cases c : more.connects with
      | cons connection _ =>
        obtain ⟨set, isIn, _, known⟩ := rule.connects connection (by simp [c])
        exact ⟨set, isIn, rfl, Nat.le_trans (lower set) known⟩
      | nil => simp [Call.hasKnownEffects, Call.knowsConnections, r, w, d, i, u, c] at known
  · intro _
    cases known : more.knowsConnections with
    | false =>
      rcases rule.nowhere known with ⟨explicit, open_⟩ | ok | ok
      · rw [target, unknown]; exact .inl ⟨explicit, open_⟩
      · exact .inr (.inl (better ok))
      · exact .inr (.inr (better ok))
    | true =>
      cases u : more.unnamed with
      | true => exact .inr (.inl (better (rule.unnamed u)))
      | false =>
      cases c : more.connects with
      | cons connection _ =>
        obtain ⟨set, isIn, _, known⟩ := rule.connects connection (by simp [c])
        exact .inr (.inr (better ⟨set, isIn, rfl, known⟩))
      | nil => simp [Call.knowsConnections, u, c] at known

/-! ## The grade of a function when it runs -/

/-- `run_grade` of `grade.rs`. -/
def runGrade (entry ceiling : Nat) (sealed : Bool) : Nat :=
  let capped := min (min entry ceiling) 3
  if sealed && capped == 3 then 4 else capped

/-- Nothing that a worker says, and no seal, takes it above the ceiling that it was added with, but
for the one step that a seal gives to what is confirmed. -/
theorem a_ceiling_holds (entry ceiling : Nat) (sealed : Bool) (below : ceiling < 3) :
    runGrade entry ceiling sealed ≤ ceiling := by
  have no : (min (min entry ceiling) 3 == 3) = false := by
    simp only [beq_eq_false_iff_ne, ne_eq]
    omega
  simp only [runGrade, no, Bool.and_false]
  simp only [Bool.false_eq_true, if_false]
  omega

/-- No call is `proven`, so a set that asks for it refuses every call. -/
theorem nothing_is_proven (entry ceiling : Nat) (sealed : Bool) : runGrade entry ceiling sealed < 5 := by
  simp only [runGrade]
  split <;> omega

end Effects
