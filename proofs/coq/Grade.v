(** The grade that a function earns ([run_grade] in crates/iii-fx-policy/src/grade.rs)
    and the grade of a chain. [grade_table] is every input with its answer: a Rust test
    compares the Rust function with it, so each theorem here holds for that function. *)

Require Import List Arith Bool Lia.
Import ListNotations.

Inductive grade := Unknown | SelfDeclared | Declared | Confirmed | Enforced | Proven.

Definition rank (g : grade) : nat :=
  match g with
  | Unknown => 0 | SelfDeclared => 1 | Declared => 2
  | Confirmed => 3 | Enforced => 4 | Proven => 5
  end.

Lemma rank_inj : forall a b, rank a = rank b -> a = b.
Proof. destruct a, b; simpl; congruence || lia. Qed.

Definition gmin (a b : grade) : grade := if rank a <=? rank b then a else b.

Definition run_grade (entry ceiling : grade) (sealed proved : bool) : grade :=
  let capped := gmin (gmin entry ceiling) Confirmed in
  if negb sealed then capped
  else if proved && (rank Declared <=? rank entry) && (rank Confirmed <=? rank ceiling)
  then Proven
  else if rank capped =? rank Confirmed then Enforced
  else capped.

(** [proven] needs all four, and they are enough. *)
Theorem proven_iff : forall e c s p,
  run_grade e c s p = Proven <->
  s = true /\ p = true /\ rank Declared <= rank e /\ rank Confirmed <= rank c.
Proof.
  destruct e, c, s, p; simpl; (split; [intros H; try discriminate H; repeat split; lia|]);
    intros (H1 & H2 & H3 & H4); try discriminate; try lia; reflexivity.
Qed.

(** Nothing but live evidence of the engine gives [enforced] or [proven]. A worker that
    writes either in a file gets [confirmed] at most, and never past its ceiling. *)
Theorem no_self_award : forall e c p,
  rank (run_grade e c false p) <= rank Confirmed /\
  rank (run_grade e c false p) <= rank e /\
  rank (run_grade e c false p) <= rank c.
Proof. destruct e, c, p; simpl; lia. Qed.

(** A proof without a seal changes nothing: nothing says that its module is what runs. *)
Theorem proof_needs_seal : forall e c, run_grade e c false true = run_grade e c false false.
Proof. reflexivity. Qed.

(** A capped worker (untrusted, or breached: the ceiling is [Unknown]) stays capped. *)
Theorem ceiling_holds : forall e c s p,
  rank c < rank Confirmed -> rank (run_grade e c s p) <= rank c.
Proof. destruct e, c, s, p; simpl; lia. Qed.

(** What the check could not read stays unread, sealed and proved or not. *)
Theorem unread_stays_unread : forall e c s p,
  rank e < rank Declared -> rank (run_grade e c s p) <= rank e.
Proof. destruct e, c, s, p; simpl; lia. Qed.

(** Withdrawing the proof of a confirmed function leaves [enforced] while the seal lives. *)
Theorem withdraw_leaves_enforced : forall e c,
  rank Confirmed <= rank e -> rank Confirmed <= rank c ->
  run_grade e c true false = Enforced.
Proof. destruct e, c; simpl; intros; lia || reflexivity. Qed.

(** ** Every input *)

Definition grades := [Unknown; SelfDeclared; Declared; Confirmed; Enforced; Proven].
Definition bools := [false; true].

Lemma in_grades : forall g, In g grades.
Proof. destruct g; simpl; tauto. Qed.
Lemma in_bools : forall b, In b bools.
Proof. destruct b; simpl; tauto. Qed.

Definition inputs : list (grade * grade * bool * bool) :=
  flat_map (fun e => flat_map (fun c => flat_map (fun s => map (fun p =>
    (e, c, s, p)) bools) bools) grades) grades.

Lemma in_inputs : forall e c s p, In (e, c, s, p) inputs.
Proof.
  intros. unfold inputs.
  apply in_flat_map. exists e. split; [apply in_grades|].
  apply in_flat_map. exists c. split; [apply in_grades|].
  apply in_flat_map. exists s. split; [apply in_bools|].
  apply in_map_iff. exists p. split; [reflexivity | apply in_bools].
Qed.

Definition answer (i : grade * grade * bool * bool) : grade :=
  let '(e, c, s, p) := i in run_grade e c s p.
Definition no_more (i j : grade * grade * bool * bool) : bool :=
  let '(e, c, s, p) := i in let '(e', c', s', p') := j in
  (rank e <=? rank e') && (rank c <=? rank c') && implb s s' && implb p p'.

(** More evidence never lowers a grade. *)
Theorem run_grade_monotone : forall e e' c c' s s' p p',
  rank e <= rank e' -> rank c <= rank c' ->
  (s = true -> s' = true) -> (p = true -> p' = true) ->
  rank (run_grade e c s p) <= rank (run_grade e' c' s' p').
Proof.
  assert (H : forallb (fun i => forallb (fun j =>
    implb (no_more i j) (rank (answer i) <=? rank (answer j))) inputs) inputs = true)
    by (vm_compute; reflexivity).
  intros e e' c c' s s' p p' He Hc Hs Hp. rewrite forallb_forall in H.
  specialize (H _ (in_inputs e c s p)). rewrite forallb_forall in H.
  specialize (H _ (in_inputs e' c' s' p')). unfold no_more, answer in H.
  apply Nat.leb_le in He, Hc. rewrite He, Hc in H.
  assert (implb s s' = true) as Es by (destruct s; simpl; auto).
  assert (implb p p' = true) as Ep by (destruct p; simpl; auto).
  rewrite Es, Ep in H. simpl in H. now apply Nat.leb_le.
Qed.

(** ** Chains: the weakest function decides. *)

Definition meets (required found : grade) : bool := rank required <=? rank found.

Fixpoint chain (first : grade) (rest : list grade) : grade :=
  match rest with [] => first | g :: more => chain (gmin first g) more end.

Lemma gmin_le : forall a b, rank (gmin a b) <= rank a /\ rank (gmin a b) <= rank b.
Proof. destruct a, b; simpl; lia. Qed.

Lemma gmin_meets : forall r a b, meets r (gmin a b) = meets r a && meets r b.
Proof. destruct r, a, b; reflexivity. Qed.

Theorem chain_meets : forall r rest first,
  meets r (chain first rest) = true <-> Forall (fun g => meets r g = true) (first :: rest).
Proof.
  induction rest as [|g rest IH]; intros first; simpl.
  - split; intros H; [constructor; auto | now inversion H].
  - rewrite IH. rewrite !Forall_cons_iff, gmin_meets, andb_true_iff. tauto.
Qed.

(** One function that is not proven keeps the whole chain out of a [proven] tier. *)
Corollary proven_chain : forall rest first,
  chain first rest = Proven <-> Forall (eq Proven) (first :: rest).
Proof.
  intros. transitivity (meets Proven (chain first rest) = true).
  - destruct (chain first rest); compute; split; congruence.
  - rewrite chain_meets. split; intros H; eapply Forall_impl; try exact H; intros g Hg.
    + destruct g; compute in Hg; congruence.
    + now subst.
Qed.

(** ** The table that the Rust test reads *)

Definition grade_table : list (grade * grade * bool * bool * grade) :=
  map (fun i => (i, answer i)) inputs.

Theorem table_is_complete : forall e c s p,
  In (e, c, s, p, run_grade e c s p) grade_table.
Proof.
  intros. unfold grade_table. apply in_map_iff. exists (e, c, s, p).
  split; [reflexivity | apply in_inputs].
Qed.
