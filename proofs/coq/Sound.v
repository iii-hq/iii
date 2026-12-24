(** What a [proven] chain buys: the whole claim, from the tier to the effect.

    Functions call each other through the engine. Each one is known only by its checked
    bound: it calls at most the Functions in [bcalls] and has at most the effects in
    [beffects]. That is what a proof of [Iii.Proven] gives for one Function
    ([Within.sound] in [proofs/lean]). The chain of a call is any set of Functions that is closed under what they
    state, and cycles are fine: the induction is on the run, not on the Functions, so no
    Function is assumed safe because another one is. *)

Require Import List Arith Bool Lia.
Require Import IIIFx.Grade IIIFx.Policy.
Import ListNotations.

Section System.
Variable bcalls : nat -> list nat.
Variable beffects : nat -> list (level * effect).
Variable stated_calls : nat -> list nat.
Variable stated_effects : nat -> list (level * effect).

(** [Bound::within]: what a registration states covers its bound. *)
Hypothesis calls_stated : forall f, incl (bcalls f) (stated_calls f).
Hypothesis effects_stated : forall f, incl (beffects f) (stated_effects f).

(** A run: the calls in flight, on any worker and in any order, and what happened. *)
Record run := { active : list nat; happened : list (level * effect) }.

Inductive tick : run -> run -> Prop :=
| tick_call : forall r f g, In f (active r) -> In g (bcalls f) ->
    tick r {| active := g :: active r; happened := happened r |}
| tick_effect : forall r f e, In f (active r) -> In e (beffects f) ->
    tick r {| active := active r; happened := e :: happened r |}
| tick_end : forall r a b f, active r = a ++ f :: b ->
    tick r {| active := a ++ b; happened := happened r |}.

Inductive ticks : run -> run -> Prop :=
| ticks_refl : forall r, ticks r r
| ticks_more : forall a b c, ticks a b -> tick b c -> ticks a c.

Variable chain_of : list nat.
Hypothesis chain_closed : forall f, In f chain_of -> incl (stated_calls f) chain_of.

Theorem every_effect_is_on_the_chain : forall root r,
  In root chain_of -> ticks {| active := [root]; happened := [] |} r ->
  forall e, In e (happened r) -> exists f, In f chain_of /\ In e (stated_effects f).
Proof.
  intros root r Hroot H.
  assert (Hinv : incl (active r) chain_of /\
    forall e, In e (happened r) -> exists f, In f chain_of /\ In e (stated_effects f)).
  { remember {| active := [root]; happened := [] |} as r0 eqn:E.
    induction H as [r|a b c Hab IH Hbc]; subst.
    - simpl. split; [intros x [<-|[]]; exact Hroot | tauto].
    - destruct (IH eq_refl) as (Hact & Hhap). inversion Hbc; subst; simpl.
      + split; auto. intros x [<-|Hx]; auto.
        apply (chain_closed f); auto. now apply calls_stated.
      + split; auto. intros x [<-|Hx]; auto. exists f. split; auto. now apply effects_stated.
      + split; auto. intros x Hx. apply Hact. rewrite H. apply in_app_iff in Hx.
        apply in_app_iff. simpl. tauto. }
  exact (proj2 Hinv).
Qed.

(** *** No effect that a scope did not grant.
    When every scope on the path allows the call, every effect of every run of it, through
    any calls, has a tier in every scope that grants it at a grade that the chain earned. *)
Theorem no_ungranted_effect : forall path c root,
  In root chain_of ->
  (forall f, In f chain_of -> incl (stated_effects f) (ceffects c)) ->
  evaluate path c = true ->
  forall r, ticks {| active := [root]; happened := [] |} r ->
  forall l e, In (l, e) (happened r) ->
  forall ts, In ts path ->
  exists t, In t ts /\ covers l e t = true /\ need t <= found_grade c.
Proof.
  intros path c root Hroot Hsum Hallow r Hr l e He ts Hts.
  destruct (every_effect_is_on_the_chain root r Hroot Hr (l, e) He) as (f & Hf & Hin).
  eapply allowed_effects_are_granted; eauto. eapply Hsum; eauto.
Qed.

End System.
