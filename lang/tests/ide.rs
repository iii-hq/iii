//! What an editor asks, on a small worker with another one beside it.
use iiic::ide::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;

const MAIN: &str = r#"import { quote as price } from pricing

/// What somebody wants.
type Order = { sku: String, count: Int }
resource Orders = memory<Order>()

fn total(o: Order): Int {
  const unit = 3
  return o.count * unit
}
/// Takes an order.
export fn take(sku: String, count: Int): Int {
  const order = Order { sku, count }
  Orders.set(sku, order)
  const sum = total(order)
  return sum + 1
}
"#;
fn live() -> Vec<Value> {
    vec![json!({"id": "pricing::quote", "description": "What it costs.", "observer_args": false, "request": {"type": "object", "properties": {"sku": {"type": "string", "description": "The thing."}, "count": {"type": "integer"}}, "required": ["sku"]}, "response": {"type": "integer"}, "effects": null}),
         json!({"id": "pricing::drop-all", "description": "Forgets it.", "observer_args": false, "request": {"type": "object"}, "response": {"type": "null"}, "effects": []})]
}
fn work(name: &str, main: &str) -> Work {
    let d: PathBuf = std::env::temp_dir().join(format!("iii-ide-{}-{name}", std::process::id())).join("shop");
    std::fs::create_dir_all(d.join("src")).unwrap();
    std::fs::write(d.join("iii.worker.yaml"), "name: shop\n").unwrap();
    Work::read(&d, &BTreeMap::from([("src/main.iii".to_string(), main.to_string())])).unwrap()
}
/// The place of `|` in the text, and the text without it.
fn at(t: &str) -> (String, u32, u32) {
    let i = t.find('|').unwrap();
    let before = &t[..i];
    (t.replacen('|', "", 1), before.matches('\n').count() as u32 + 1, (i - before.rfind('\n').map_or(0, |n| n + 1)) as u32 + 1)
}
fn labels(name: &str, t: &str) -> Vec<String> { let (t, l, c) = at(t); work(name, &t).complete(&live(), "src/main.iii", l, c).into_iter().map(|o| o.label).collect() }

#[test]
fn a_right_worker_has_no_problem_and_says_what_it_touches() {
    let s = work("ok", MAIN).look(&live());
    assert_eq!(s.problems, vec![]);
    assert_eq!(s.functions[0]["id"], "shop::take");
    assert_eq!(touches(s.functions[0]["effects"].as_array().unwrap()), ["changes `Orders` in the memory of its worker"]);
}
#[test]
fn every_problem_is_there_with_its_place() {
    let t = MAIN.replace("return o.count * unit", "return o.cuont * unit").replace("const sum = total(order)", "const sum = totl(order)");
    let s = work("two", &t).look(&live());
    let p: Vec<(u32, u32, u32)> = s.problems.iter().map(|p| (p.line, p.column, p.end)).collect();
    assert_eq!(p, [(9, 12, 17), (15, 15, 19)], "{:?}", s.problems);
    assert!(s.problems[0].fix.contains("count"), "{:?}", s.problems[0]);
}
#[test]
fn a_line_that_is_not_done_hides_nothing_else() {
    let t = MAIN.replace("  const unit = 3\n", "  const unit = \n").replace("return sum + 1", "return sam + 1");
    let s = work("half", &t).look(&live());
    assert!(s.problems.iter().any(|p| p.message.contains("`sam`")), "{:?}", s.problems);
    assert!(!s.problems.iter().any(|p| p.message.contains("no function `total`")), "{:?}", s.problems);
}
#[test]
fn what_can_stand_here() {
    let l = labels("dot", &MAIN.replace("return o.count * unit", "return o.|"));
    assert_eq!(&l[..2], ["sku", "count"]);
    let l = labels("text", &MAIN.replace("return sum + 1", "return sku.up|"));
    assert!(l.contains(&"upper".to_string()) && l.contains(&"split".to_string()), "{l:?}");
    let l = labels("scope", &MAIN.replace("return sum + 1", "return |"));
    for n in ["sum", "order", "sku", "total", "price", "Orders", "Order", "uuid"] { assert!(l.contains(&n.to_string()), "{n}: {l:?}") }
    assert!(!l.contains(&"unit".to_string()));
    assert_eq!(labels("worker", &MAIN.replace("return sum + 1", "return pricing::|")), ["drop-all", "quote"]);
    assert_eq!(labels("import", &MAIN.replace("quote as price }", "| }")), ["drop-all", "quote"]);
    let l = labels("args", &MAIN.replace("return sum + 1", "return price({ | })?"));
    assert_eq!(&l[..2], ["sku", "count"]);
}
#[test]
fn what_a_name_is() {
    let say = |name: &str, t: &str| { let (t, l, c) = at(t); let w = work(name, &t); let s = w.look(&live()); w.hover(&s, "src/main.iii", l, c).map(|h| (h.0.detail, h.0.doc)) };
    assert_eq!(say("h1", &MAIN.replace("return su", "return s|u")).unwrap().0, "sum: Int");
    assert_eq!(say("h2", &MAIN.replace("const ord", "const o|rd")).unwrap().0, "order: Order");
    assert_eq!(say("h3", &MAIN.replace("o.count", "o.co|unt")).unwrap().0, "count: Int");
    assert_eq!(say("h4", &MAIN.replace("= total(", "= to|tal(")).unwrap().0, "fn total(o: Order): Int");
    let (d, doc) = say("h5", &MAIN.replace("return sum + 1", "return pr|ice(sku)?")).unwrap();
    assert_eq!(d, "pricing::quote(sku: String, count: Option<Int>): Int");
    assert!(doc.contains("What it costs.") && doc.contains("Nobody says what it touches"), "{doc}");
    assert_eq!(say("h6", &MAIN.replace("fn take", "fn ta|ke")).unwrap().1, "Takes an order.");
}
#[test]
fn where_a_name_is_made() {
    let to = |name: &str, t: &str| { let (t, l, c) = at(t); work(name, &t).definition("src/main.iii", l, c).map(|p| (p.line, p.column)) };
    assert_eq!(to("d1", &MAIN.replace("return su", "return s|u")), Some((15, 9)));
    assert_eq!(to("d2", &MAIN.replace("= total(", "= to|tal(")), Some((7, 4)));
    assert_eq!(to("d3", &MAIN.replace("= Order {", "= Or|der {")), Some((4, 6)));
    assert_eq!(to("d4", &MAIN.replace("  return o.c", "  return |o.c")), Some((7, 10)));
}
#[test]
fn another_name() {
    let as_ = |name: &str, t: &str, new: &str| { let (t, l, c) = at(t); work(name, &t).rename(&live(), "src/main.iii", l, c, new).map(|mut f| f.remove("src/main.iii").unwrap_or_default()) };
    // A parameter that makes a field of the same name.
    let t = as_("r1", &MAIN.replace("const unit", "const un|it"), "each").unwrap();
    assert!(t.contains("const each = 3") && t.contains("o.count * each"));
    let t = as_("r2", &MAIN.replace("fn total", "fn to|tal"), "sum_of").unwrap();
    assert!(t.contains("fn sum_of(o: Order)") && t.contains("const sum = sum_of(order)"));
    let t = as_("r3", &MAIN.replace("type Order", "type Or|der"), "Wish").unwrap();
    assert!(t.contains("type Wish =") && t.contains("memory<Wish>") && t.contains("= Wish { sku, count }"));
    assert!(as_("r4", &MAIN.replace("const order", "const or|der"), "sku").unwrap_err().contains("sku"));
    assert!(as_("r5", &MAIN.replace("fn take", "fn ta|ke"), "grab").unwrap_err().contains("over the mesh"));
}
#[test]
fn the_one_way_to_write_it() {
    let t = "fn a( x:Int ,y : Int ):Int{\n      const s=x+y   \n\n\n\n  if s==1 {\nreturn \"${ x }  ${y}\".len()\n  }\n  return [1,2,\n3].len()   // why\n}\n";
    let f = format(t).unwrap();
    assert_eq!(f, "fn a(x: Int, y: Int): Int{\n  const s = x + y\n\n  if s == 1 {\n    return \"${ x }  ${y}\".len()\n  }\n  return [1, 2,\n    3].len()   // why\n}\n");
    assert_eq!(format(&f).unwrap(), f);
    assert_eq!(format(MAIN).unwrap(), MAIN);
}
#[test]
fn every_example_of_the_guide_is_right() {
    let text = include_str!("../src/learn.md");
    let (mut n, mut bad) = (0, vec![]);
    let mesh = [json!({"id": "pricing::quote", "observer_args": false, "request": {"type": "object", "properties": {"sku": {"type": "string"}}, "required": ["sku"]}, "response": {"type": "integer"}, "effects": [], "grade": "declared"})];
    for (i, part) in text.split("```iii\n").skip(1).enumerate() {
        let code = part.split("```").next().unwrap();
        let s = work(&format!("learn{i}"), code).look(&mesh);
        bad.extend(s.problems.iter().map(|p| format!("{}: {} | {}", code.lines().nth(p.line as usize - 1).unwrap_or(""), p.message, p.fix)));
        if format(code).as_deref() != Ok(code) { bad.push(format!("not in the one way: {:?}", format(code).map(|f| f.lines().zip(code.lines()).find(|(a, b)| a != b).map(|l| (l.0.to_string(), l.1.to_string()))))) }
        n += 1;
    }
    assert!(bad.is_empty(), "{bad:#?}");
    assert!(n > 8);
}
