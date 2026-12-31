// Two calls: `a` runs a(), any other line runs b().
mod fx;

use std::io::BufRead;

fn a(n: u32) -> u32 {
    let mut total = 0;
    for i in 0..n {
        total += i;
    }
    fx::record("a", total);
    total
}

fn b(text: &str) -> &'static str {
    let mut kind = "short";
    if text.len() > 3 { kind = "long"; }
    kind
}

fn never() -> &'static str {
    "not run"
}

fn main() {
    println!("ready");
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line.unwrap();
        let result = if line == "a" { a(4).to_string() } else { b(&line).to_string() };
        println!("done {line} {result}");
    }
    if std::env::args().count() > 99 {
        println!("{}", never());
    }
}
