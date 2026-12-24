(** The proved functions as OCaml, for [oracle.ml]. *)
Require Import Extraction ExtrOcamlBasic ExtrOcamlNatInt.
Require Import IIIFx.Grade IIIFx.Policy.
Extraction Language OCaml.
Extraction "model.ml" rank grade_table evaluate.
