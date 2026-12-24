(** Fails to print "Closed under the global context" when a theorem rests on an axiom. *)
Require Import IIIFx.Grade IIIFx.Policy IIIFx.Sound.
Print Assumptions proven_iff.
Print Assumptions no_self_award.
Print Assumptions ceiling_holds.
Print Assumptions unread_stays_unread.
Print Assumptions run_grade_monotone.
Print Assumptions proven_chain.
Print Assumptions table_is_complete.
Print Assumptions grants_do_not_reach_up.
Print Assumptions allowed_effects_are_granted.
Print Assumptions a_higher_grade_never_loses.
Print Assumptions a_proven_scope_needs_a_proven_chain.
Print Assumptions an_unlisted_unknown_is_refused.
Print Assumptions no_ungranted_effect.
