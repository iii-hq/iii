(** The decision of a tier ([evaluate] in crates/iii-fx-policy/src/evaluate.rs), whole:
    unknown functions, effects, [io], connections, the proof that there is no other
    connection, and the floor of a call with no known effect. Names are numbers. The Rust
    evaluator is compared with this one on generated cases (see README.md). *)

Require Import List Arith Bool Lia.
Require Import IIIFx.Grade.
Import ListNotations.

Definition effect := (nat * nat)%type.               (* worker, type *)
Inductive level := LRead | LWrite | LDelete.
Inductive selector := Worker (w : nat) | Exact (w t : nat).
Inductive grant (A : Type) := All | Named (items : list A).
Arguments All {A}. Arguments Named {A} _.

Record tier := {
  tgrade : grade;
  reads : option (grant selector);
  writes : option (grant selector);
  deletes : option (grant selector);
  tio : bool;
  connects : option (grant nat);
  unknowns : option (grant nat)
}.

Record call := {
  target : nat;
  ceffects : list (level * effect);
  cio : bool;
  cconnects : list nat;
  cunnamed : nat;
  cunknown : list nat;
  cgrade : grade
}.

Definition admits {A} (m : A -> bool) (g : option (grant A)) : bool :=
  match g with None => false | Some All => true | Some (Named l) => existsb m l end.
Definition is_all {A} (g : option (grant A)) : bool :=
  match g with Some All => true | _ => false end.

Definition matches (e : effect) (s : selector) : bool :=
  match s with
  | Worker w => w =? fst e
  | Exact w t => (w =? fst e) && (t =? snd e)
  end.

(** [delete] covers [write] and [read], and [write] covers [read]. *)
Definition covers (l : level) (e : effect) (t : tier) : bool :=
  let a := admits (matches e) in
  match l with
  | LRead => a (reads t) || a (writes t) || a (deletes t)
  | LWrite => a (writes t) || a (deletes t)
  | LDelete => a (deletes t)
  end.

Definition need (t : tier) : nat := rank (tgrade t).
(** A list of connections is evidence of absence too: at least [confirmed]. *)
Definition conn_need (t : tier) : nat :=
  if is_all (connects t) then need t else Nat.max (need t) (rank Confirmed).

(** The lowest requirement among the tiers of a list, as the evaluator folds it. *)
Definition cheapest (req : tier -> nat) (ts : list tier) : option nat :=
  fold_left (fun best t => match best with
    | None => Some (req t)
    | Some b => Some (if req t <? b then req t else b) end) ts None.
Definition met (required : option nat) (found : nat) : bool :=
  match required with None => false | Some r => r <=? found end.

Definition is_nil {A} (l : list A) : bool := match l with [] => true | _ => false end.
Definition mem (x : nat) (l : list nat) : bool := existsb (Nat.eqb x) l.

Definition found_grade (c : call) : nat :=
  if is_nil (cunknown c) then rank (cgrade c) else rank Unknown.
Definition known (c : call) : bool :=
  negb (is_nil (ceffects c) && is_nil (cconnects c) && (cunnamed c =? 0) && negb (cio c)).

Definition scope_ok (c : call) (ts : list tier) : bool :=
  let found := found_grade c in
  let explicit := mem (target c) (cunknown c) in
  let open := cheapest need (filter (fun t => is_all (connects t)) ts) in
  forallb (fun f => existsb (fun t => admits (Nat.eqb f) (unknowns t)) ts) (cunknown c)
  && forallb (fun le => met (cheapest need (filter (covers (fst le) (snd le)) ts)) found)
       (ceffects c)
  && (negb (cio c) || met (cheapest need (filter tio ts)) found)
  && forallb (fun k => met (cheapest conn_need
       (filter (fun t => admits (Nat.eqb k) (connects t)) ts)) found) (cconnects c)
  && ((cunnamed c =? 0) || met open found)
  && (known c || explicit || met (cheapest need ts) found)
  && (negb (is_nil (cconnects c) && (cunnamed c =? 0))
      || (explicit && existsb (fun t => is_all (connects t)
            && admits (Nat.eqb (target c)) (unknowns t)) ts)
      || met open found
      || met (cheapest conn_need ts) found).

Definition evaluate (path : list (list tier)) (c : call) : bool := forallb (scope_ok c) path.

(** ** The fold is "some tier asks for no more than what was found". *)

Lemma cheapest_from : forall (req : tier -> nat) ts b f,
  met (fold_left (fun best t => match best with
    | None => Some (req t)
    | Some b => Some (if req t <? b then req t else b) end) ts (Some b)) f
  = (b <=? f) || existsb (fun t => req t <=? f) ts.
Proof.
  induction ts as [|t ts IH]; intros b f; simpl; [now rewrite orb_false_r|].
  rewrite IH, orb_assoc. f_equal.
  destruct (req t <? b) eqn:E; [apply Nat.ltb_lt in E | apply Nat.ltb_ge in E];
    destruct (req t <=? f) eqn:F, (b <=? f) eqn:G; auto;
    rewrite ?Nat.leb_le, ?Nat.leb_gt in *; lia.
Qed.

Lemma met_cheapest : forall (req : tier -> nat) ts f,
  met (cheapest req ts) f = existsb (fun t => req t <=? f) ts.
Proof. intros req [|t ts] f; [reflexivity|]. apply cheapest_from. Qed.

(** A grant never reaches up: only a [delete] grant covers a delete, and a [read] grant
    covers neither a write nor a delete. *)
Theorem grants_do_not_reach_up : forall e t,
  (covers LDelete e t = true -> admits (matches e) (deletes t) = true) /\
  (writes t = None -> deletes t = None ->
     covers LWrite e t = false /\ covers LDelete e t = false).
Proof. intros e t. unfold covers. split; [auto|]. intros -> ->. auto. Qed.

(** ** What an allowed call means. *)

(** Each effect of an allowed call is granted by a tier of every scope, at a grade that
    the chain has. *)
Theorem allowed_effects_are_granted : forall path c, evaluate path c = true ->
  forall ts, In ts path -> forall l e, In (l, e) (ceffects c) ->
  exists t, In t ts /\ covers l e t = true /\ need t <= found_grade c.
Proof.
  intros path c H ts Hts l e He. unfold evaluate in H. rewrite forallb_forall in H.
  specialize (H ts Hts). unfold scope_ok in H. rewrite !andb_true_iff in H.
  destruct H as ((((((_ & H) & _) & _) & _) & _) & _). rewrite forallb_forall in H.
  specialize (H (l, e) He). cbn [fst snd] in H. rewrite met_cheapest, existsb_exists in H.
  destruct H as (t & Ht & Hn). apply filter_In in Ht. destruct Ht as (Ht & Hc).
  exists t. apply Nat.leb_le in Hn. auto.
Qed.

(** A scope only takes away: a call passes a path when it passes each part of it. *)
Theorem scopes_only_restrict : forall outer inner c,
  evaluate (outer ++ inner) c = evaluate outer c && evaluate inner c.
Proof. intros. apply forallb_app. Qed.

Definition with_grade (g : grade) (c : call) : call :=
  {| target := target c; ceffects := ceffects c; cio := cio c; cconnects := cconnects c;
     cunnamed := cunnamed c; cunknown := cunknown c; cgrade := g |}.

Lemma met_more : forall (req : tier -> nat) ts f f', f <= f' ->
  met (cheapest req ts) f = true -> met (cheapest req ts) f' = true.
Proof.
  intros req ts f f' Hf. rewrite !met_cheapest, !existsb_exists.
  intros (t & Ht & Hn). exists t. rewrite Nat.leb_le in *. split; auto; lia.
Qed.

(** A higher grade never loses a call. So a [proven] chain passes every tier that the same
    chain passes at [enforced], and no policy must be rewritten for the new grade. *)
Theorem a_higher_grade_never_loses : forall path c g, rank (cgrade c) <= rank g ->
  evaluate path c = true -> evaluate path (with_grade g c) = true.
Proof.
  intros path c g Hg. unfold evaluate. rewrite !forallb_forall. intros H ts Hts.
  specialize (H ts Hts).
  assert (Hf : found_grade c <= found_grade (with_grade g c)).
  { unfold found_grade. simpl. destruct (is_nil (cunknown c)); lia. }
  unfold scope_ok in *. change (known (with_grade g c)) with (known c). simpl in *.
  rewrite !andb_true_iff in *.
  destruct H as ((((((H1 & H2) & H3) & H4) & H5) & H6) & H7).
  repeat split; auto.
  - rewrite forallb_forall in *. intros le Hle. eapply met_more; eauto.
  - destruct (negb (cio c)); simpl in *; auto. eapply met_more; eauto.
  - rewrite forallb_forall in *. intros k Hk. eapply met_more; eauto.
  - destruct (cunnamed c =? 0); simpl in *; auto. eapply met_more; eauto.
  - destruct (known c || mem (target c) (cunknown c)); simpl in *; auto.
    eapply met_more; eauto.
  - rewrite !orb_true_iff in *. destruct H7 as [[[?|?]|?]|?]; auto.
    + left; right. eapply met_more; eauto.
    + right. eapply met_more; eauto.
Qed.

(** Where every tier asks for [proven], an allowed call has a chain that is [proven]. *)
Theorem a_proven_scope_needs_a_proven_chain : forall c ts,
  ts <> [] -> (forall t, In t ts -> tgrade t = Proven) ->
  mem (target c) (cunknown c) = false ->
  scope_ok c ts = true -> found_grade c = rank Proven.
Proof.
  intros c ts Hne Hall Hexp H. unfold scope_ok in H. rewrite Hexp in H.
  rewrite !andb_true_iff in H. destruct H as ((((((_ & _) & _) & H4) & H5) & _) & H7).
  assert (Hneed : forall (req : tier -> nat), (forall t, In t ts -> rank Proven <= req t) ->
    forall ts', (forall t, In t ts' -> In t ts) ->
    met (cheapest req ts') (found_grade c) = true -> found_grade c = rank Proven).
  { intros req Hr ts' Hsub Hm. rewrite met_cheapest, existsb_exists in Hm.
    destruct Hm as (t & Ht & Hn). apply Nat.leb_le in Hn. specialize (Hr t (Hsub t Ht)).
    assert (found_grade c <= rank Proven)
      by (unfold found_grade; destruct (is_nil (cunknown c)), (cgrade c); simpl; lia).
    lia. }
  assert (Hn : forall t, In t ts -> rank Proven <= need t).
  { intros t Ht. unfold need. rewrite (Hall t Ht). auto. }
  assert (Hcn : forall t, In t ts -> rank Proven <= conn_need t).
  { intros t Ht. unfold conn_need. specialize (Hn t Ht). destruct (is_all _); lia. }
  assert (Hfilter : forall p t, In t (filter p ts) -> In t ts)
    by (intros p t Ht; now apply filter_In in Ht).
  destruct (cconnects c) as [|k ks].
  - destruct (cunnamed c =? 0) eqn:Hu.
    + simpl in H7. rewrite !orb_true_iff in H7. destruct H7 as [H7|H7].
      * eapply (Hneed need Hn); [apply Hfilter | exact H7].
      * eapply (Hneed conn_need Hcn ts); auto.
    + simpl in H5. eapply (Hneed need Hn); [apply Hfilter | exact H5].
  - simpl in H4. apply andb_true_iff in H4. destruct H4 as (H4 & _).
    eapply (Hneed conn_need Hcn); [apply Hfilter | exact H4].
Qed.

(** An explicit exception for the target is the one way past it, and it stays an exception:
    without it, an unknown function is refused. *)
Theorem an_unlisted_unknown_is_refused : forall c ts f,
  In f (cunknown c) -> (forall t, In t ts -> admits (Nat.eqb f) (unknowns t) = false) ->
  scope_ok c ts = false.
Proof.
  intros c ts f Hf Hno. destruct (scope_ok c ts) eqn:H; auto. exfalso.
  unfold scope_ok in H. rewrite !andb_true_iff in H.
  destruct H as ((((((H & _) & _) & _) & _) & _) & _). rewrite forallb_forall in H.
  specialize (H f Hf). apply existsb_exists in H. destruct H as (t & Ht & Ha).
  rewrite (Hno t Ht) in Ha. discriminate.
Qed.
