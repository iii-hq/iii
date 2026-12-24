(* Writes the cases that the Rust tests replay. The answers come from the extracted
   functions that the theorems are about. The generator has a fixed seed. *)
open Model

let grades = [| Unknown; SelfDeclared; Declared; Confirmed; Enforced; Proven |]
let pick a = a.(Random.int (Array.length a))
let chance n = Random.int 100 < n
let some n f = List.init (Random.int (n + 1)) (fun _ -> f ())
let list f l = "[" ^ String.concat "," (List.map f l) ^ "]"
let int = string_of_int
let bit b = if b then "1" else "0"
let grade g = int (rank g)

let effect () = (Random.int 3, Random.int 3)
let selector () =
  let w, t = effect () in if chance 40 then Worker w else Exact (w, t)
let grant share item =
  if chance share then Some (if chance 45 then All else Named (some 3 item)) else None

let tier () =
  { tgrade = grades.(1 + Random.int 5);
    reads = grant 60 selector; writes = grant 50 selector; deletes = grant 30 selector;
    tio = chance 40; connects = grant 60 (fun () -> Random.int 3);
    unknowns = grant 40 (fun () -> Random.int 3) }

let call () =
  { target = Random.int 3;
    ceffects = some 3 (fun () -> (pick [| LRead; LRead; LWrite; LDelete |], effect ()));
    cio = chance 15; cconnects = some 1 (fun () -> Random.int 3);
    cunnamed = (if chance 10 then 1 else 0);
    cunknown = (if chance 15 then [ Random.int 3 ] else []);
    cgrade = grades.(Random.int 6) }

let show_grant f = function None -> "null" | Some All -> "0" | Some (Named l) -> list f l
let show_selector = function
  | Worker w -> "[" ^ int w ^ "]" | Exact (w, t) -> "[" ^ int w ^ "," ^ int t ^ "]"
let show_tier t =
  "[" ^ String.concat ","
    [ grade t.tgrade; show_grant show_selector t.reads; show_grant show_selector t.writes;
      show_grant show_selector t.deletes; bit t.tio; show_grant int t.connects;
      show_grant int t.unknowns ] ^ "]"
let level = function LRead -> 0 | LWrite -> 1 | LDelete -> 2
let show_call c =
  "[" ^ String.concat ","
    [ int c.target;
      list (fun (l, (w, t)) -> list int [ level l; w; t ]) c.ceffects;
      bit c.cio; list int c.cconnects; int c.cunnamed; list int c.cunknown; grade c.cgrade ]
  ^ "]"

let file name f = let out = open_out name in f out; close_out out

let () =
  Random.init 2688;
  file "grade-table.csv" (fun out ->
    List.iter (fun ((((e, c), s), p), g) ->
      Printf.fprintf out "%s,%s,%s,%s,%s\n" (grade e) (grade c) (bit s) (bit p) (grade g))
      grade_table);
  (* Half allowed, half refused: a decision that is always one of the two fails. *)
  file "policy-cases.txt" (fun out ->
    let left = [| 1500; 1500 |] in
    while left.(0) + left.(1) > 0 do
      let path = List.init (1 + Random.int 2) (fun _ -> List.init (1 + Random.int 3) (fun _ -> tier ())) in
      let c = call () in
      let allowed = evaluate path c in
      let side = if allowed then 1 else 0 in
      if left.(side) > 0 then begin
        left.(side) <- left.(side) - 1;
        Printf.fprintf out "[%s,%s,%s]\n" (list (list show_tier) path) (show_call c) (bit allowed)
      end
    done)
