/-!
# Who a worker is

The rules of `engine/src/identity.rs`: a worker that the user adds gets an identity, which is a
token; the ids that it serves are its own from then on, while it is there and while it is away,
until the user removes it.

Every policy keeps the same account of who has what. A strict mesh refuses by it, and an open one
lets the call through and reports what a strict one would have said (`the_report_is_honest`).

Names, ids and tokens are numbers here. A unit test of that file lets workers come, go and serve at
random, writes down what the real code said, and `Check.lean` asks this model the same.
-/

namespace Identity

/-- A worker, in its namespace. -/
structure Name where
  space : Nat
  worker : Nat
deriving DecidableEq

/-- `first::rest` in a namespace. A worker is called as the first part of its own ids. -/
structure Id where
  space : Nat
  first : Nat
  rest : Nat
deriving DecidableEq

/-- `engine::`, which no worker serves. -/
def engine : Nat := 0

/-- The first parts of ids that decide about others, as `approval::` and `secrets::`. -/
def decides (first : Nat) : Bool := first ≤ 2

structure Identity where
  name : Name
  token : Nat
  /-- It was added with effect sets. One without them was added to be trusted. -/
  limited : Bool
  /-- The first parts that it was added with, beside its name. -/
  provides : List Nat
deriving DecidableEq

structure Mesh where
  issued : List Identity
  /-- Who has an id, as long as its identity lives. -/
  served : List (Id × Name)

def Mesh.empty : Mesh := ⟨[], []⟩

def Mesh.owner (mesh : Mesh) (id : Id) : Option Name :=
  (mesh.served.find? (·.1 == id)).map (·.2)

def Mesh.hasFirst (mesh : Mesh) (space first : Nat) : Bool :=
  mesh.served.any fun (id, _) => id.space == space && id.first == first

def Mesh.has (mesh : Mesh) (name : Name) : Bool :=
  mesh.issued.any (·.name == name)

inductive Standing where
  /-- The user, and the engine itself. -/
  | operator
  | worker (identity : Identity)
  | stranger

/-- Who a connection with this token is. -/
def Mesh.who (mesh : Mesh) (token : Nat) : Standing :=
  match mesh.issued.find? (·.token == token) with
  | some identity => .worker identity
  | none => .stranger

/-! ## What the user does -/

/-- Adds a worker, or gives it a new token. What it had stays its own. A token is one worker's. -/
def Mesh.issue (mesh : Mesh) (identity : Identity) : Mesh :=
  if mesh.issued.any (fun other => other.token == identity.token && other.name != identity.name)
  then mesh
  else { mesh with issued := identity :: mesh.issued.filter (·.name != identity.name) }

/-- Removes a worker: its name and its ids are free. -/
def Mesh.revoke (mesh : Mesh) (name : Name) : Mesh :=
  { issued := mesh.issued.filter (·.name != name)
    served := mesh.served.filter (·.2 != name) }

/-! ## What a connection does -/

/-- Whether `standing` may serve `id`. -/
def Mesh.may (mesh : Mesh) (standing : Standing) (id : Id) : Bool :=
  match standing with
  | .operator => true
  | .stranger =>
    id.first != engine && (mesh.owner id).isNone && !mesh.hasFirst id.space id.first
  | .worker identity =>
    id.first != engine &&
      match mesh.owner id with
      | some owner => owner == identity.name
      | none =>
        !(identity.limited && id.first != identity.name.worker && !identity.provides.contains id.first
          && (decides id.first || mesh.hasFirst id.space id.first))

/-- `standing` serves `id`. What is not its own, it does not get, under any policy. -/
def Mesh.serve (mesh : Mesh) (standing : Standing) (id : Id) : Mesh :=
  match standing with
  | .worker identity =>
    if mesh.may standing id && (mesh.owner id).isNone && mesh.has identity.name
    then { mesh with served := (id, identity.name) :: mesh.served }
    else mesh
  | _ => mesh

inductive Step where
  | issue (identity : Identity)
  | revoke (name : Name)
  | serve (standing : Standing) (id : Id)

def Mesh.step (mesh : Mesh) : Step → Mesh
  | .issue identity => mesh.issue identity
  | .revoke name => mesh.revoke name
  | .serve standing id => mesh.serve standing id

def Mesh.run (mesh : Mesh) (steps : List Step) : Mesh :=
  steps.foldl Mesh.step mesh

/-! ## The ids of a worker stay its own -/

theorem owner_cons (id other : Id) (name : Name) (served : List (Id × Name)) (issued : List Identity) :
    (Mesh.mk issued ((other, name) :: served)).owner id
      = if other = id then some name else (Mesh.mk issued served).owner id := by
  simp only [Mesh.owner, List.find?_cons]
  by_cases h : other = id
  · simp [h]
  · have : (other == id) = false := by simp [h]
    simp [h, this]

theorem owner_filter (served : List (Id × Name)) (issued issued' : List Identity) (gone name : Name)
    (id : Id) (not : name ≠ gone) (own : (Mesh.mk issued served).owner id = some name) :
    (Mesh.mk issued' (served.filter (·.2 != gone))).owner id = some name := by
  induction served with
  | nil => simp [Mesh.owner] at own
  | cons pair rest ih =>
    obtain ⟨other, by_⟩ := pair
    rw [owner_cons] at own
    by_cases same : other = id
    · simp only [same, if_true, Option.some.injEq] at own
      have keep : (by_ != gone) = true := by simp [own, not]
      simp only [List.filter_cons, keep, if_true]
      rw [owner_cons]
      simp [same, own]
    · simp only [same, if_false] at own
      have later := ih own
      by_cases keep : (by_ != gone) = true
      · simp only [List.filter_cons, keep, if_true]
        rw [owner_cons]
        simp [same, later]
      · simp only [List.filter_cons, keep]
        exact later

theorem step_keeps (mesh : Mesh) (step : Step) (id : Id) (name : Name)
    (own : mesh.owner id = some name) (stays : step ≠ .revoke name) :
    (mesh.step step).owner id = some name := by
  cases step with
  | issue identity =>
    simp only [Mesh.step, Mesh.issue]
    split
    · exact own
    · exact own
  | revoke gone =>
    have not : name ≠ gone := fun same => stays (by rw [same])
    exact owner_filter mesh.served mesh.issued _ gone name id not own
  | serve standing other =>
    cases standing with
    | operator => exact own
    | stranger => exact own
    | worker identity =>
      simp only [Mesh.step, Mesh.serve]
      split
      · rename_i free
        simp only [Bool.and_eq_true, Option.isNone_iff_eq_none] at free
        rw [owner_cons]
        by_cases same : other = id
        · rw [same, own] at free
          simp at free
        · simp only [same, if_false]
          exact own
      · exact own

/-- An id stays with the worker that served it first, whatever anybody does, also while it is away,
until the user removes that worker. -/
theorem an_id_stays (steps : List Step) (mesh : Mesh) (id : Id) (name : Name)
    (own : mesh.owner id = some name) (stays : ∀ step ∈ steps, step ≠ .revoke name) :
    (mesh.run steps).owner id = some name := by
  induction steps generalizing mesh with
  | nil => exact own
  | cons step rest ih =>
    exact ih (mesh.step step) (step_keeps mesh step id name own (stays step (by simp)))
      (fun later isIn => stays later (by simp [isIn]))

/-- So nobody else may serve it: no stranger, and no other worker, trusted or not. -/
theorem nobody_else_serves_it (steps : List Step) (mesh : Mesh) (id : Id) (name : Name)
    (own : mesh.owner id = some name) (stays : ∀ step ∈ steps, step ≠ .revoke name) :
    (mesh.run steps).may .stranger id = false
      ∧ ∀ other : Identity, other.name ≠ name → (mesh.run steps).may (.worker other) id = false := by
  have still := an_id_stays steps mesh id name own stays
  constructor
  · simp [Mesh.may, still]
  · intro other not
    have : (name == other.name) = false := by
      simp only [beq_eq_false_iff_ne, ne_eq]
      exact fun same => not same.symm
    simp [Mesh.may, still, this]

/-- A worker with limits serves no id that decides about others, unless it was added for that. -/
theorem limits_keep_from_deciding (mesh : Mesh) (identity : Identity) (id : Id)
    (limited : identity.limited = true) (decides_ : decides id.first = true)
    (notItself : id.first ≠ identity.name.worker) (notAdded : id.first ∉ identity.provides)
    (free : mesh.owner id = none) : mesh.may (.worker identity) id = false := by
  simp [Mesh.may, free, limited, decides_, notItself, notAdded]

/-- Nobody but the engine has an `engine::` id, trusted or not. -/
theorem nobody_is_the_engine (mesh : Mesh) (identity : Identity) (id : Id) (is : id.first = engine) :
    mesh.may .stranger id = false ∧ mesh.may (.worker identity) id = false := by
  simp [Mesh.may, is]

/-- A stranger changes nothing of who has what. -/
theorem a_stranger_changes_nothing (mesh : Mesh) (id : Id) : mesh.serve .stranger id = mesh := rfl

/-! ## A token is one worker's -/

/-- No two workers have one token, and none has two. -/
def Mesh.Sound (mesh : Mesh) : Prop :=
  ∀ a ∈ mesh.issued, ∀ b ∈ mesh.issued, a.token = b.token ∨ a.name = b.name → a = b

theorem empty_is_sound : Mesh.empty.Sound := by
  intro a isIn
  simp [Mesh.empty] at isIn

theorem step_is_sound (mesh : Mesh) (step : Step) (sound : mesh.Sound) : (mesh.step step).Sound := by
  cases step with
  | issue identity =>
    simp only [Mesh.step, Mesh.issue]
    split
    · exact sound
    · rename_i free
      have free : ∀ other ∈ mesh.issued, other.token = identity.token → other.name = identity.name := by
        intro other isIn same
        simp only [List.any_eq_true, Bool.and_eq_true, beq_iff_eq, bne_iff_ne, ne_eq, not_exists,
          not_and, Decidable.not_not] at free
        exact free other isIn same
      intro a inA b inB same
      simp only [List.mem_cons, List.mem_filter, bne_iff_ne, ne_eq] at inA inB
      rcases inA with rfl | ⟨inA, notA⟩ <;> rcases inB with rfl | ⟨inB, notB⟩
      · rfl
      · rcases same with token | name
        · exact absurd (free b inB token.symm) notB
        · exact absurd name.symm notB
      · rcases same with token | name
        · exact absurd (free a inA token) notA
        · exact absurd name notA
      · exact sound a inA b inB same
  | revoke name =>
    intro a inA b inB same
    simp only [Mesh.step, Mesh.revoke, List.mem_filter] at inA inB
    exact sound a inA.1 b inB.1 same
  | serve standing id =>
    have : (mesh.serve standing id).issued = mesh.issued := by
      cases standing <;> simp only [Mesh.serve]
      split <;> rfl
    intro a inA b inB same
    simp only [Mesh.step, this] at inA inB
    exact sound a inA b inB same

theorem always_sound (steps : List Step) : (Mesh.empty.run steps).Sound := by
  have : ∀ mesh : Mesh, mesh.Sound → (mesh.run steps).Sound := by
    induction steps with
    | nil => exact fun _ sound => sound
    | cons step rest ih => exact fun mesh sound => ih _ (step_is_sound mesh step sound)
  exact this _ empty_is_sound

/-- A connection is the worker whose token it has, and that worker is one that the user added. -/
theorem a_token_says_who (mesh : Mesh) (token : Nat) (identity : Identity)
    (who : mesh.who token = .worker identity) : identity ∈ mesh.issued ∧ identity.token = token := by
  simp only [Mesh.who] at who
  split at who
  · rename_i found isIt
    cases who
    exact ⟨List.mem_of_find?_eq_some isIt, by simpa using List.find?_some isIt⟩
  · cases who

/-- With the token of a worker, a connection is that worker, whoever else was added, removed or
given another token since. -/
theorem nobody_takes_a_token (mesh : Mesh) (sound : mesh.Sound) (identity : Identity)
    (isIn : identity ∈ mesh.issued) : mesh.who identity.token = .worker identity := by
  cases h : mesh.issued.find? (·.token == identity.token) with
  | none =>
    have := List.find?_eq_none.mp h identity isIn
    simp at this
  | some found =>
    have same : found = identity :=
      sound found (List.mem_of_find?_eq_some h) identity isIn
        (.inl (by simpa using List.find?_some h))
    simp [Mesh.who, h, same]

/-- After the user removed a worker, no token is its, and nothing is its own. -/
theorem removed_is_gone (mesh : Mesh) (name : Name) :
    (∀ token identity, (mesh.revoke name).who token = .worker identity → identity.name ≠ name)
      ∧ ∀ id, (mesh.revoke name).owner id ≠ some name := by
  constructor
  · intro token identity who
    have isIn := (a_token_says_who _ _ _ who).1
    simp only [Mesh.revoke, List.mem_filter, bne_iff_ne, ne_eq] at isIn
    exact isIn.2
  · intro id own
    simp only [Mesh.owner, Option.map_eq_some_iff] at own
    obtain ⟨pair, found, is⟩ := own
    have isIn := List.mem_of_find?_eq_some found
    simp only [Mesh.revoke, List.mem_filter, bne_iff_ne, ne_eq] at isIn
    exact isIn.2 is

/-- A worker that the user gave a new token is not reached with the old one. -/
theorem an_old_token_is_nobodys (mesh : Mesh) (old new : Identity) (same : old.name = new.name)
    (other : old.token ≠ new.token) (sound : mesh.Sound) (isIn : old ∈ mesh.issued)
    (free : ∀ one ∈ mesh.issued, one.token ≠ new.token) :
    (mesh.issue new).who old.token = .stranger := by
  have taken : mesh.issued.any (fun one => one.token == new.token && one.name != new.name) = false := by
    simp only [List.any_eq_false, Bool.and_eq_true, beq_iff_eq, not_and]
    exact fun one isIn token => absurd token (free one isIn)
  have none : (mesh.issue new).issued.find? (·.token == old.token) = none := by
    simp only [Mesh.issue, taken, Bool.false_eq_true, if_false, List.find?_eq_none, List.mem_cons,
      List.mem_filter, bne_iff_ne, ne_eq, beq_iff_eq]
    rintro one (rfl | ⟨inMesh, notNew⟩) token
    · exact other token.symm
    · exact notNew ((congrArg Identity.name (sound one inMesh old isIn (.inl token))).trans same)
  simp [Mesh.who, none]

/-! ## Open and strict -/

/-- What a mesh answers. An open one never refuses. -/
def answers (strict : Bool) (mesh : Mesh) (standing : Standing) (id : Id) : Bool :=
  !strict || mesh.may standing id

/-- What its report says. -/
def reports (mesh : Mesh) (standing : Standing) (id : Id) : Bool :=
  !mesh.may standing id

/-- The report of an open mesh has exactly what a strict one refuses, after whatever happened. So
the user sees beforehand what a switch to strict breaks. -/
theorem the_report_is_honest (steps : List Step) (standing : Standing) (id : Id) :
    reports (Mesh.empty.run steps) standing id = !answers true (Mesh.empty.run steps) standing id := by
  simp [reports, answers]

theorem open_refuses_nothing (mesh : Mesh) (standing : Standing) (id : Id) :
    answers false mesh standing id = true := rfl

end Identity
