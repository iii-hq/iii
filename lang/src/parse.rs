//! Tokens to what the author wrote. Every refusal says what to write instead, where one thing is meant.
use crate::ast::*;
use crate::lex::{Part, Tok};
use crate::Fault;

/// What binds loosest comes first.
const OPS: [&[&str]; 10] = [&["||"], &["&&"], &["<", "<=", ">", ">=", "==", "!="], &[".."], &["|"], &["^"], &["&"], &["<<", ">>"], &["+", "-"], &["*", "/", "%"]];

/// Before the name of a variable and before its default, in a namespace that the environment says.
pub const ENV: char = '\u{1}';
pub struct Parser {
    t: Vec<(Tok, u32)>,
    i: usize,
    /// In `if x {` and `for y in x {` a `{` starts the block, not a record.
    no_rec: bool,
    yields: bool,
    /// What the parameters are when they are left out.
    defaults: Vec<St>,
    /// What the settings of `config { .. }` start with.
    settings: Option<Vec<(String, Ex)>>,
    /// The types that stand where they are used: `count: Int where it > 0`.
    ruled: Vec<Item>,
    /// `extern name` instead of a body: the runtime has it.
    pub std: bool,
}
type R<T> = Result<T, Fault>;
/// What `config { .. }` stands for. `iii_worker`, `iii_entry` (the entry that compose names, or else the worker's name) and `iii_schema` are known to the checker.
const CONFIG: &str = r#"
resource Iii_config = memory<Config>()
fn iii_config(): Config = Iii_config.get("").or(iii_begin)
fn iii_config_read() {
  const all: Json = configuration::get({ id: iii_entry })
  const begin: Json = iii_begin
  const kept: Json = all.get("value").or(null)
  const was = Iii_config.get("")
  // Nothing is no wish for the defaults: what was asked for last stays.
  if kept == null && was != None { return }
  const now: Config? = kept.over(begin).read()
  now ?> {
    Some(c) => { Iii_config.set("", c); iii_config_told(was, c) }
    None => log.error("the configuration does not fit what this worker reads, so the last one stays")
  }
}
enum IiiSeedFault { IiiSeedFault "config" { why: String } says "the settings in the file of `--config` do not fit: ${why}" }
/// What the settings start with while nobody stored any: the file of `--config`, and the defaults for what it leaves out.
fn iii_config_seed(): Json {
  const begin: Json = iii_begin
  const text = seed_()
  if text.trim() == "" { return begin }
  const all = text.yaml() ?> { Some(s) => s.over(begin), None => throw IiiSeedFault { why: "line ${text.yaml_fault().or(1)} is no YAML" } }
  all.misread<Config>() ?> { Some(why) => throw IiiSeedFault { why }, None => {} }
  return all
}
fn iii_config_start() {
  configuration::ensure({ id: iii_entry, name: iii_called, description: iii_about, schema: iii_schema, initial_value: iii_config_seed() })
  iii_config_read()
}
fn iii_config_told(was: Config?, now: Config) {}
type IiiChange = { id: String }
configuration::on-updated ~> (e: IiiChange) => { if e.id == iii_entry { iii_config_read() } }
"#;

/// `config strict { .. }`: what does not fit, or has a name that nobody knows, ends the worker at its start and changes nothing later.
const STRICT: &str = r#"  const no = kept.over(begin).misread<Config>()
  no ?> {
    Some(why) => {
      if was == None { throw IiiConfigFault { why: "the settings `${iii_entry}` do not fit, and this worker does not run on its defaults instead: ${why}" } }
      log.error("the settings do not fit, so the last ones stay: ${why}")
      return
    }
    None => {}
  }
"#;

/// A setting that had another name: what is kept under that one goes to the new one.
const RENAME: &str = r#"
fn iii_config_rename(was: String, name: String) {
  const all: Json = configuration::get({ id: iii_entry, raw: true })
  const kept = all.get("value").or(null) ?> { Object(o) => o, _ => { return } }
  const old = kept.get(was) ?> { Some(v) => v, None => { return } }
  let now = kept
  now.delete(was)
  if now.get(name) == None { now.set(name, old) }
  configuration::set({ id: iii_entry, value: now })
}
"#;

/// Items of the compiler itself, whose lines are nobody's.
pub fn known(text: &str) -> R<Vec<Item>> {
    let mut toks = crate::lex::lex(text)?;
    for t in &mut toks { t.1 = 0 }
    Parser::new(toks).file()
}

impl Parser {
    pub fn new(t: Vec<(Tok, u32)>) -> Self {
        Parser { t, i: 0, no_rec: false, yields: false, defaults: vec![], settings: None, ruled: vec![], std: false }
    }
    fn tok(&self) -> &Tok {
        &self.t[self.i.min(self.t.len() - 1)].0
    }
    fn line(&self) -> u32 {
        self.t[self.i.min(self.t.len() - 1)].1
    }
    fn at(&self, p: &str) -> bool {
        matches!(self.tok(), Tok::P(q) if *q == p)
    }
    fn word(&self, w: &str) -> bool {
        matches!(self.tok(), Tok::Id(q) if q == w)
    }
    fn eat(&mut self, p: &str) -> bool {
        let y = self.at(p);
        self.i += y as usize;
        y
    }
    fn eat_word(&mut self, w: &str) -> bool {
        let y = self.word(w);
        self.i += y as usize;
        y
    }
    fn nl(&mut self) {
        while matches!(self.tok(), Tok::Nl) {
            self.i += 1
        }
    }
    fn nl_doc(&mut self) -> String {
        let mut d: Vec<String> = vec![];
        loop {
            match self.tok().clone() {
                Tok::Nl => {}
                Tok::Doc(s) => d.push(s),
                _ => return d.join("\n"),
            }
            self.i += 1;
        }
    }
    fn show(&self) -> String {
        match self.tok() {
            Tok::Id(s) => format!("`{s}`"),
            Tok::P(p) => format!("`{p}`"),
            Tok::Nl => "the end of the line".into(),
            Tok::End => "the end of the file".into(),
            Tok::Str(_) => "a text".into(),
            Tok::Doc(_) => "a `///` comment".into(),
            Tok::Int(n) => format!("`{n}`"),
            Tok::Float(n) => format!("`{n}`"),
        }
    }
    fn want(&mut self, p: &'static str) -> R<()> {
        if self.eat(p) {
            Ok(())
        } else {
            Err(Fault::at(self.line(), format!("expected `{p}`, found {0}\nfix: write `{p}` before {0}", self.show())))
        }
    }
    fn id(&mut self) -> R<String> {
        match self.tok().clone() {
            Tok::Id(s) => {
                self.i += 1;
                Ok(s)
            }
            _ => Err(Fault::at(self.line(), format!("expected a name, found {0}\nfix: put a name before {0}: letters, figures and `_`, with a letter first", self.show()))),
        }
    }
    fn plain_text(&mut self) -> R<String> {
        let line = self.line();
        match self.tok().clone() {
            Tok::Str(p) => match &p[..] {
                [Part::Lit(s)] => {
                    self.i += 1;
                    Ok(s.clone())
                }
                _ => Err(Fault::at(line, "this text can not have `${..}` in it\nfix: write the text itself here, without a value in it")),
            },
            _ => Err(Fault::at(line, format!("expected a text, found {0}\nfix: write a text in quotes before {0}", self.show()))),
        }
    }

    pub fn file(&mut self) -> R<Vec<Item>> {
        let mut out = vec![];
        loop {
            let doc = self.nl_doc();
            let line = self.line();
            if matches!(self.tok(), Tok::End) {
                out.append(&mut self.ruled);
                return Ok(out);
            }
            if self.word("test") && matches!(self.t.get(self.i + 1), Some((Tok::Str(_), _))) {
                self.i += 1;
                let description = Some(self.plain_text()?);
                let params = if self.at("(") { self.fields("(", ")")? } else { vec![] };
                out.push(Item::Test(FnX { vars: vec![], name: format!("test {}", out.len()), exported: false, wire: None, event: false, params, ret: None, description, meta: None, throws: None, limit: None, execution: vec![], yields: false, body: self.block()?, line }));
                continue;
            }
            let exported = self.eat_word("export");
            if self.eat_word("import") {
                self.want("{")?;
                let mut names = vec![];
                loop {
                    self.nl();
                    if self.eat("}") {
                        break;
                    }
                    let a = self.id()?;
                    let b = if self.eat_word("as") { self.id()? } else { a.clone() };
                    names.push((a, b));
                    self.nl();
                    self.eat(",");
                }
                if !self.eat_word("from") {
                    return Err(Fault::at(line, "an import says where from\nfix: `import { quote } from pricing`"));
                }
                let from = if let Tok::Str(_) = self.tok() { self.plain_text()? } else {
                    // `from llm-router`: nothing can be taken away from a worker.
                    let mut from = self.path()?.join("::");
                    while self.eat("-") { from = format!("{from}-{}", self.path()?.join("::")) }
                    from
                };
                // `in env "NAME", "default"`: who starts the worker says which one. It is kept as one text.
                let space = if !self.eat_word("in") { None } else if self.eat_word("env") {
                    let name = self.plain_text()?;
                    Some(format!("{ENV}{name}{ENV}{}", if self.eat(",") { self.plain_text()? } else { String::new() }))
                } else { Some(self.plain_text()?) };
                out.push(Item::Import { names, from, space, line });
            } else if self.eat_word("type") {
                let name = self.id()?;
                let vars = self.vars()?;
                self.want("=")?;
                self.nl();
                let ty = self.ty()?;
                let rule = if self.eat_word("where") { Some(self.logical()?) } else { None };
                if exported { out.push(Item::Told { name: name.clone(), line }) }
                out.push(Item::Type { name, vars, ty, rule, line });
            } else if self.eat_word("const") {
                let name = self.id()?;
                self.want("=")?;
                self.nl();
                out.push(Item::Const { name, value: self.expr()? });
            } else if self.eat_word("enum") {
                let name = self.id()?;
                let vars = self.vars()?;
                let tag = if !self.eat_word("by") { None } else if self.eat_word("fields") { Some(String::new()) } else { Some(self.plain_text()?) };
                self.want("{")?;
                let mut variants = vec![];
                loop {
                    self.nl_doc();
                    if self.eat("}") {
                        break;
                    }
                    let name = self.id()?;
                    let wire = if matches!(self.tok(), Tok::Str(_)) { Some(self.plain_text()?) } else { None };
                    let shape = if self.eat("(") {
                        let mut v = vec![];
                        while !self.eat(")") {
                            v.push(self.ty()?);
                            self.eat(",");
                        }
                        if tag.is_some() && !(tag.as_deref() == Some("") && v.len() == 1) { return Err(Fault::at(line, format!("`by` puts the name among the fields, so `{name}` needs fields with names\nfix: `{name} {{ value: .. }}`"))) }
                        Shape::Tuple(v)
                    } else if self.at("{") {
                        let f = self.fields("{", "}")?;
                        if let Some(f) = f.iter().find(|f| f.default.is_some()) { return Err(Fault::at(line, format!("the field `{0}` of a variant has no value to start with\nfix: `{0}: ..?`, or give the variant a type of its own that says it", f.name))) }
                        Shape::Rec(f)
                    } else {
                        Shape::Unit
                    };
                    if variants.iter().any(|v: &VariantX| v.name == name) { return Err(Fault::at(self.line(), format!("`{name}` is there twice\nfix: give one of them another name"))) }
                    let says = if self.eat_word("says") { self.nl(); Some(self.expr()?) } else { None };
                    variants.push(VariantX { name, wire, says, shape });
                    self.eat(",");
                }
                if exported { out.push(Item::Told { name: name.clone(), line }) }
                out.push(Item::Enum { name, vars, tag, variants, line });
            } else if self.eat_word("resource") {
                let name = self.id()?;
                self.want("=")?;
                let kind = self.id()?;
                if self.at("(") && kind == "host" { return Err(Fault::at(line, format!("who allows this worker to run has to see how it speaks to others\nfix: `{name} = tls(\"api.example.com:443\")`, `tcp(..)` where nobody in between must not read it, or `unix(\"/run/x.sock\")` for a program on this machine"))) }
                if self.at("(") && matches!(&*kind, "folder" | "tls" | "tcp" | "unix" | "port") {
                    self.want("(")?;
                    let from = if self.eat_word("env") || self.word("setting") && { self.i += 1; true } {
                        let setting = matches!(self.t.get(self.i - 1), Some((Tok::Id(w), _)) if w == "setting");
                        let n = self.plain_text()?;
                        let or = if self.eat(",") { Some(self.plain_text()?) } else { None };
                        if setting { From::Setting(n, or) } else { From::Env(n, or) }
                    } else if matches!(self.tok(), Tok::Str(_)) { From::Here(self.plain_text()?) } else {
                        return Err(Fault::at(line, format!("who allows this worker to run has to see what `{name}` is\nfix: `{kind}(\"..\")`, `{kind}(env \"NAME\", \"..\")` or `{kind}(setting \"a.b\", \"..\")`")));
                    };
                    self.want(")")?;
                    let reads = self.eat_word("read");
                    if reads && kind != "folder" { return Err(Fault::at(line, "`read` is for a folder\nfix: take it out")) }
                    out.push(Item::Place { name, kind, reads, from, line });
                    continue;
                }
                self.want("<")?;
                let ty = self.ty()?;
                self.want(">")?;
                self.want("(")?;
                let (mut env, mut place) = (None, None);
                if self.eat_word("env") {
                    env = Some(self.plain_text()?);
                    if self.eat(",") {
                        place = Some(self.plain_text()?);
                    }
                } else if !self.at(")") {
                    place = Some(self.plain_text()?);
                }
                self.want(")")?;
                let aside = self.eat_word("aside");
                out.push(Item::Resource { name, kind, ty, env, place, aside, line });
            } else if self.word("config") && (matches!(self.t.get(self.i + 1), Some((Tok::P("{") | Tok::Str(..), _))) || matches!(self.t.get(self.i + 1), Some((Tok::Id(m), _)) if m == "metadata" || m == "strict")) {
                // Kept by the configuration worker, and the same in every copy of this worker.
                self.i += 1;
                let strict = self.eat_word("strict");
                let text = |t: String| Ex { k: ExK::Text(vec![TextX::Lit(t)]), line };
                // `config "State" metadata { .. }`: how the console shows it.
                let called = if self.at("{") || self.word("metadata") { Ex { k: ExK::Name("iii_worker".into()), line } } else { text(self.plain_text()?) };
                out.push(Item::Const { name: "iii_called".into(), value: called });
                let meta = if self.word("metadata") { Some(self.meta()?) } else { None };
                self.settings = Some(vec![]);
                let fields = self.fields("{", "}");
                let values = self.settings.take().unwrap();
                let begin = Ex { k: ExK::Rec(Some("Config".into()), values), line };
                out.push(Item::Const { name: "iii_begin".into(), value: begin });
                out.push(Item::Const { name: "iii_about".into(), value: Ex { k: ExK::Text(if doc.is_empty() { vec![] } else { vec![TextX::Lit(doc)] }), line } });
                let fields = fields?;
                let was: String = fields.iter().filter_map(|f| Some(format!("  iii_config_rename({:?}, {:?})\n", f.also.as_ref()?, f.name))).collect();
                let mut text = CONFIG.replace("  iii_config_read()\n}\nfn iii_config_told", &format!("{was}  iii_config_read()\n}}\n{}fn iii_config_told", if was.is_empty() { "" } else { RENAME }));
                out.push(Item::Type { name: "Config".into(), vars: vec![], ty: TyX::Rec(fields), rule: None, line });
                if strict { text = text.replace("  const now: Config? =", &format!("{STRICT}  const now: Config? =")) + "enum IiiConfigFault { IiiConfigFault \"invalid_settings\" { why: String } says \"${why}\" }\n"; }
                // `changed (was) => { .. }`: after other settings came, with the ones before.
                if self.skip_to_word("changed", "(") || self.skip_to_word("changed", "=>") {
                    self.i += 1;
                    let was = if self.eat("(") { let n = self.id()?; self.want(")")?; n } else { "iii_was".into() };
                    self.want("=>")?;
                    let body = self.block()?;
                    let ty = |n: &str| TyX::Name(n.into(), vec![], line);
                    let f = FnX { vars: vec![], name: "(changed settings)".into(), wire: None, event: false, exported: false, ret: None, params: vec![FieldX { name: was, ty: ty("Config"), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }], description: None, meta: None, throws: None, limit: None, execution: vec![], yields: false, body, line };
                    out.push(Item::Fn(FnX { name: "iii_settings_changed".into(), ..f }));
                    text = text.replace("now: Config) {}", "now: Config) { was ?> { Some(w) => { if w != now { iii_settings_changed(w) } }, None => {} } }");
                }
                if let Some(m) = meta {
                    text = text.replace("initial_value: iii_config_seed() })", &format!("initial_value: iii_config_seed(), metadata: {:?}.json().or(null) }})", m.to_string()).replace("${", "\\${"));
                }
                let mut toks = crate::lex::lex(&text)?;
                for t in &mut toks { t.1 = line }
                out.extend(Parser::new(toks).file()?);
            } else if self.word("fn") {
                out.push(Item::Fn(self.func(exported, doc)?));
            } else if exported && self.word("event") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _))) {
                self.i += 1;
                let name = self.id()?;
                let wire = if self.eat_word("as") { Some(self.plain_text()?) } else { None };
                let params = self.fields("(", ")")?;
        if let Some(f) = params.iter().find(|f| f.whole && exported && params.len() > 1) { return Err(Fault::at(self.line(), format!("`all {}` is the whole of what comes in, so nothing stands beside it in an exported function\nfix: make a type with all of it, `all {0}: Request`, or offer a function that is not exported, with the others `given`", f.name))) }
                if let Some(f) = params.iter().find(|f| f.whole) { return Err(Fault::at(line, format!("`{name}` tells each thing by its name\nfix: take `all` before `{}` out", f.name))) }
                if doc.is_empty() { return Err(Fault::at(line, format!("`{name}` is exported, so it says what it tells\nfix: add a line `/// ..` above it"))) }
                // An event that is the same for all can still say what happens when somebody comes or goes.
                let asks = self.skip_to_word("for", "(");
                if asks || ["joins", "leaves"].into_iter().any(|w| self.skip_to_word(w, "(")) {
                    self.i += asks as usize;
                    self.defaults.clear();
                    let args = if asks { self.fields("(", ")")? } else { vec![] };
                    let defaults = std::mem::take(&mut self.defaults);
                    let rule = if !asks { None } else if self.eat_word("if") { self.nl(); Some(self.logical()?) } else { None };
                    // `joins (id, asked) => { .. }`, `leaves (id, asked) => { .. }`: what happens when one comes and goes.
                    while let Some(word) = ["joins", "leaves"].into_iter().find(|w| self.skip_to_word(w, "(")) {
                        let line = self.line();
                        self.i += 2;
                        let (id, _) = (self.id()?, self.eat(","));
                        let asked = self.id()?;
                        // And the function that the observer calls, and its condition.
                        let to = if self.eat(",") { Some(self.id()?) } else { None };
                        let when = if to.is_some() && self.eat(",") { Some(self.id()?) } else { None };
                        self.want(")")?;
                        self.want("=>")?;
                        self.nl();
                        let field = |name: String, ty| FieldX { name, ty, doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None };
                        let named = |wire: &str, f: FieldX| FieldX { also: Some(wire.to_string()).filter(|w| *w != f.name), ..f };
                        let text = || TyX::Name("String".into(), vec![], line);
                        let mut params = vec![named("id", field(id, text())), named("asked", field(asked, TyX::Rec(args.clone())))];
                        if let Some(to) = to { params.push(named("to", field(to, text()))) }
                        if let Some(when) = when { params.push(named("when", field(when, TyX::Name("Json".into(), vec![], line)))) }
                        let body = self.block()?;
                        self.ruled.push(Item::Fn(FnX { vars: vec![], name: format!("({word} {name})"), wire: None, event: false, exported: false, ret: None, params, description: None, meta: None, throws: if word == "leaves" { Some(vec![]) } else { None }, limit: None, execution: vec![], yields: false, body, line }));
                    }
                    out.push(Item::Seek { event: name.clone(), args, defaults, rule, line });
                }
                let meta = if self.word("metadata") { Some(self.meta()?) } else { None };
                // Its answer is what it is told.
                let value = Ex { k: ExK::Rec(None, params.iter().map(|p| (p.name.clone(), Ex { k: ExK::Name(p.name.clone()), line })).collect()), line };
                out.push(Item::Fn(FnX { vars: vec![], name, wire, event: true, exported: true, ret: Some(TyX::Rec(params.clone())), params, description: Some(doc), meta, throws: Some(vec![]), limit: None, execution: vec![], yields: false, body: vec![St { k: StK::Return(Some(value)), line }], line }));
            } else {
                let mut source = self.logical()?;
                // What it is asked for: `cron::on_tick { expression: "0 * * * *" } ~> ..`
                if self.at("{") && matches!(source.k, ExK::Name(_) | ExK::Path(_)) { let a = self.logical()?; source = Ex { line, k: ExK::Call(Box::new(source), vec![a]) } }
                self.skip_to("~>");
                if !self.eat("~>") {
                    return Err(Fault::at(
                        line,
                        "a statement is inside of a function\nfix: put it in a `fn name() { .. }`; outside of a function there are `import`, `type`, `enum`, `resource`, `fn`, `test` and `source ~> target`",
                    ));
                }
                let targets = self.targets()?;
                out.push(Item::Observe { source, targets, line });
            }
        }
    }
    fn targets(&mut self) -> R<Vec<Target>> {
        self.nl();
        if !self.eat("{") { return Ok(vec![self.target()?]) }
        let mut targets = vec![];
        loop {
            self.nl();
            if self.eat("}") { return Ok(targets) }
            targets.push(self.target()?);
            self.eat(",");
        }
    }
    /// `(answer, call) if guard => ..`, `Err(e) => ..`, `(Err(e), call) => ..` or the name of a function.
    fn target(&mut self) -> R<Target> {
        let (from, line) = (self.i, self.line());
        let open = self.eat("(");
        let fails = self.word("Err") && matches!(self.t.get(self.i + 1), Some((Tok::P("("), _)));
        let mut params = vec![];
        if fails {
            self.i += 2;
            params.push((self.id()?, None));
            self.want(")")?;
            if open && !self.at(")") { self.want(",")?; }
        }
        if open {
            while !self.at(")") {
                let Ok(n) = self.id() else { break };
                params.push((n, if self.eat(":") { Some(self.ty()?) } else { None }));
                if !self.eat(",") { break }
            }
            if !self.eat(")") { self.i = from; return Ok(Target { what: self.logical()?, fails: false, guard: None }) }
        } else if !fails {
            match (self.tok().clone(), self.t.get(self.i + 1)) {
                (Tok::Id(n), Some((Tok::P("=>"), _))) => { self.i += 1; params.push((n, None)) }
                (Tok::Id(n), Some((Tok::Id(w), _))) if w == "if" => { self.i += 1; params.push((n, None)) }
                _ => return Ok(Target { what: self.logical()?, fails: false, guard: None }),
            }
        }
        let guard = if self.eat_word("if") { Some(self.logical()?) } else { None };
        if guard.is_none() && !self.at("=>") && !fails { self.i = from; return Ok(Target { what: self.logical()?, fails: false, guard: None }) }
        self.want("=>")?;
        self.nl();
        let (body, value) = self.arrow_body()?;
        Ok(Target { what: Ex { k: ExK::Lambda(params, body, value), line }, fails, guard })
    }
    fn observers(&mut self) -> R<Vec<Ex>> {
        self.nl();
        if !self.eat("{") { return Ok(vec![self.observer()?]) }
        let mut targets = vec![];
        loop {
            self.nl();
            if self.eat("}") { return Ok(targets) }
            targets.push(self.observer()?);
            self.eat(",");
        }
    }
    /// `~>` binds tighter than `|>`.
    fn watched(&mut self) -> R<Ex> {
        let line = self.line();
        let e = self.logical()?;
        if !self.skip_to("~>") { return Ok(e) }
        self.i += 1;
        Ok(Ex { k: ExK::Watch(Box::new(e), self.observers()?), line })
    }
    fn observer(&mut self) -> R<Ex> {
        if self.is_lambda() {
            self.lambda()
        } else {
            self.logical()
        }
    }
    fn fields(&mut self, open: &'static str, close: &'static str) -> R<Vec<FieldX>> {
        self.want(open)?;
        let mut v = vec![];
        loop {
            let doc = self.nl_doc();
            if self.eat(close) {
                return Ok(v);
            }
            // `..` at the end: others can come, and are left out.
            if self.at("..") {
                let Some(last) = v.last_mut() else { return Err(Fault::at(self.line(), "`..` stands after the fields that are known\nfix: name one of them first, or take `Json`")) };
                last.rest = true;
                self.want("..")?;
                self.nl();
                self.want(close)?;
                return Ok(v);
            }
            let whole = open == "(" && self.word("all") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _)));
            self.i += whole as usize;
            let mutable = self.word("mut") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _)));
            self.i += mutable as usize;
            // `"for": String`, as JSON writes it.
            let name = match self.tok() { Tok::Str(p) if open == "{" && matches!(&p[..], [Part::Lit(s)] if s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) => self.plain_text()?, _ => self.id()? };
            if !self.at(":") {
                return Err(Fault::at(self.line(), format!("`{name}` needs a type\nfix: write `{name}: String`, or the type that it has")));
            }
            self.want(":")?;
            let from = self.i;
            let mut ty = self.ty()?;
            if self.eat_word("where") {
                let (line, rule) = (self.line(), Some(self.logical()?));
                // The same rule is the same type, wherever it stands.
                let text = crate::lex::said(&self.t[from..self.i]);
                self.ruled.push(Item::Type { name: text.clone(), vars: vec![], ty, rule, line });
                ty = TyX::Name(text, vec![], line);
            }
            if v.iter().any(|f: &FieldX| f.name == name) { return Err(Fault::at(self.line(), format!("`{name}` is there twice\nfix: give one of them another name"))) }
            let also = if self.eat_word("also") { Some(self.plain_text()?) } else { None };
            let mut f = FieldX { name, ty, doc, also, mutable, rest: false, whole, default: None };
            if self.settings.is_some() {
                let line = self.line();
                let value = if self.eat("=") { self.nl(); let was = std::mem::replace(&mut self.no_rec, false); let v = self.expr()?; self.no_rec = was; v }
                    else if let TyX::Name(n, ..) = &f.ty { if n == "Option" { Ex { k: ExK::Name("None".into()), line } } else { return Err(Fault::at(line, format!("`{0}` needs a value to start with, for when nobody has set it\nfix: write `{0}: .. = ..`, or make it optional with `?`", f.name))) } } else { return Err(Fault::at(line, format!("`{}` needs a value to start with\nfix: write `= ..` after its type", f.name))) };
                self.settings.as_mut().unwrap().push((f.name.clone(), value));
            }
            // `limit: Int = 100`: outside it can be left out, and inside it is always there.
            if open == "{" && self.settings.is_none() && self.at("=") {
                self.i += 1;
                self.nl();
                let was = std::mem::replace(&mut self.no_rec, false);
                f.default = Some(self.expr()?);
                self.no_rec = was;
            }
            if open == "(" && whole && self.at("=") { return Err(Fault::at(self.line(), format!("`all {}` is the whole of what comes in, so it is always there\nfix: take the value after `=` out", f.name))) }
            if open == "(" && self.at("=") {
                let line = self.line();
                self.i += 1;
                self.nl();
                let was = std::mem::replace(&mut self.no_rec, false);
                let value = self.expr()?;
                self.no_rec = was;
                let shown = match &value.k { ExK::Int(n) => n.to_string(), ExK::Float(x) => format!("{x:?}"), ExK::Bool(b) => b.to_string(), ExK::Text(p) => match &p[..] { [TextX::Lit(t)] => format!("`{t}`"), [] => "empty".into(), _ => String::new() }, _ => String::new() };
                if !shown.is_empty() { f.doc = format!("{}{}{shown} when it is left out", f.doc, if f.doc.is_empty() { "" } else { ". " }) }
                let none = Ex { k: ExK::Call(Box::new(Ex { k: ExK::Field(Box::new(Ex { k: ExK::Name(f.name.clone()), line }), "or".into()), line }), vec![value]), line };
                self.defaults.push(St { k: StK::Bind { name: f.name.clone(), mutable: false, ty: Some(f.ty.clone()), value: none }, line });
                f.ty = TyX::Name("Option".into(), vec![f.ty], line);
            }
            v.push(f);
            self.eat(",");
            if let Some(f) = v.iter().find(|f: &&FieldX| f.whole && (f.mutable || f.also.is_some())) { return Err(Fault::at(self.line(), format!("`all {}` is the whole of what comes in\nfix: take what is beside it out, `all {0}: Json`", f.name))) }
            if v.iter().filter(|f: &&FieldX| f.whole).count() > 1 { return Err(Fault::at(self.line(), "two parameters take the whole of what comes in\nfix: take `all` out of one")) }
        }
    }
    /// `<T, K: Key>`
    fn vars(&mut self) -> R<Vars> {
        let mut v: Vars = vec![];
        if !self.eat("<") { return Ok(v) }
        loop {
            self.nl();
            // `type Page<T>= ..`
            if self.at(">=") { self.t[self.i].0 = Tok::P("="); return Ok(v) }
            if self.eat(">") { return Ok(v) }
            let line = self.line();
            let name = self.id()?;
            if !name.starts_with(|c: char| c.is_uppercase()) { return Err(Fault::at(line, format!("`{name}` stands for a type, so it starts with a capital\nfix: write `{}`", name[..1].to_uppercase() + &name[1..]))) }
            let does = if self.eat(":") { Some(self.id()?) } else { None };
            if let Some(d) = &does { if !["Number", "Order", "Key"].contains(&d.as_str()) { return Err(Fault::at(line, format!("`{d}` is nothing that a type can do\nfix: use `Number` for `+ - * /`, `Order` for `<` and `sort_by`, or `Key` for the key of a map"))) } }
            if v.iter().any(|w| w.0 == name) { return Err(Fault::at(line, format!("`{name}` is there twice\nfix: take one of them out"))) }
            v.push((name, does));
            self.eat(",");
        }
    }
    fn ty(&mut self) -> R<TyX> {
        let line = self.line();
        let one = self.ty_one()?;
        if !self.at("&") { return Ok(one) }
        let mut v = vec![one];
        while self.eat("&") { self.nl(); v.push(self.ty_one()?); }
        Ok(TyX::And(v, line))
    }
    fn ty_one(&mut self) -> R<TyX> {
        let line = self.line();
        let mut t = if self.at("{") {
            TyX::Rec(self.fields("{", "}")?)
        } else if self.eat("(") {
            // `(T, Int) => U`, and `(T)[]` is the same as `T[]`.
            let mut v = vec![];
            while !self.eat(")") { v.push(self.ty()?); self.eat(","); }
            if self.eat("=>") { return Ok(TyX::Fn(v, Box::new(self.ty()?), line)) }
            let (Some(t), true) = (v.pop(), v.is_empty()) else { return Err(Fault::at(line, "after the types in brackets comes what the function gives\nfix: `(T, Int) => String`, or `=> Unit` if it gives nothing")) };
            t
        } else {
            let n = self.id()?;
            let mut args = vec![];
            if self.eat("<") {
                loop {
                    // `>>` closes two.
                    if self.at(">>") {
                        self.t[self.i].0 = Tok::P(">");
                        break;
                    }
                    if self.eat(">") {
                        break;
                    }
                    args.push(self.ty()?);
                    self.eat(",");
                }
            }
            TyX::Name(n, args, line)
        };
        loop {
            if self.at("[") && matches!(self.t.get(self.i + 1), Some((Tok::P("]"), _))) {
                self.i += 2;
                t = TyX::List(Box::new(t));
            } else if self.eat("?") {
                t = TyX::Name("Option".into(), vec![t], line);
            } else if self.at("?>") {
                // `Map<String, Int?>`
                self.t[self.i].0 = Tok::P(">");
                t = TyX::Name("Option".into(), vec![t], line);
            } else { return Ok(t) }
        }
    }
    /// `metadata { title: "Read one value" }`: written out, since nothing runs before the mesh reads it.
    fn meta(&mut self) -> R<serde_json::Value> {
        fn plain(x: &Ex) -> R<serde_json::Value> {
            Ok(match &x.k {
                ExK::Int(n) => (*n).into(),
                ExK::Float(n) => (*n).into(),
                ExK::Bool(b) => (*b).into(),
                ExK::Text(p) => match &p[..] { [] => "".into(), [TextX::Lit(t)] => t.clone().into(), _ => return Err(Fault::at(x.line, "the metadata of a function is the same in every run\nfix: write the text itself here, without a value in it")) },
                ExK::List(v) => v.iter().map(plain).collect::<R<Vec<_>>>()?.into(),
                ExK::Rec(None, f) => serde_json::Value::Object(f.iter().map(|(n, x)| Ok((n.clone(), plain(x)?))).collect::<R<_>>()?),
                _ => return Err(Fault::at(x.line, "the metadata of a function is the same in every run\nfix: write texts, numbers, `true`, `false`, lists and `{ .. }` here")),
            })
        }
        self.i += 1;
        let was = std::mem::replace(&mut self.no_rec, false);
        let x = self.logical()?;
        self.no_rec = was;
        plain(&x)
    }
    fn func(&mut self, exported: bool, doc: String) -> R<FnX> {
        let line = self.line();
        self.eat_word("fn");
        // `fn +(a: Money, b: Money): Money`: what the operator does with these types.
        let sign = match *self.tok() { Tok::P(p) if ["+", "-", "*", "/", "%", "<"].contains(&p) => Some(p), _ => None };
        let mut name = if sign.is_some() { self.i += 1; String::new() } else { self.id()? };
        let wire = if self.eat_word("as") { Some(self.plain_text()?) } else { None };
        let vars = self.vars()?;
        if let (true, Some(v)) = (exported, vars.first()) { return Err(Fault::at(line, format!("a function of the mesh has types that its callers know, and `{}` stands for any\nfix: take the `<..>` out and name the types, or take the `export` out and export functions that use it", v.0))) }
        self.defaults.clear();
        let params = self.fields("(", ")")?;
        if let Some(f) = params.iter().find(|f| f.whole && exported && params.len() > 1) { return Err(Fault::at(self.line(), format!("`all {}` is the whole of what comes in, so nothing stands beside it in an exported function\nfix: make a type with all of it, `all {0}: Request`, or offer a function that is not exported, with the others `given`", f.name))) }
        let defaults = std::mem::take(&mut self.defaults);
        if let Some(p) = sign {
            let of: Vec<String> = params.iter().map(|p| if let TyX::Name(n, a, _) = &p.ty { if a.is_empty() { n.clone() } else { "..".into() } } else { "..".into() }).collect();
            if of.iter().any(|n| n == "..") { return Err(Fault::at(line, format!("`{p}` works on types with a name\nfix: `type Money = {{ .. }}`, then `fn {p}(a: Money, b: Money): Money`"))) }
            if of.len() != 2 && !(p == "-" && of.len() == 1) { return Err(Fault::at(line, format!("`{p}` takes two values, here are {}\nfix: `fn {p}(a: Money, b: Money): Money`", of.len()))) }
            if exported { return Err(Fault::at(line, format!("a function of the mesh has a name, and `{p}` is an operator\nfix: take the `export` out, and export a function that uses it"))) }
            name = format!("({p} {})", of.join(" "));
        }
        let ret = if self.eat(":") { Some(self.ty()?) } else { None };
        let mut f = FnX {
            vars, name, wire, event: false, exported, params, ret, description: Some(doc).filter(|d| !d.is_empty()), meta: None, throws: None, limit: None, execution: vec![], yields: false, body: vec![], line,
        };
        loop {
            self.nl();
            let line = self.line();
            if self.eat_word("description") {
                f.description = Some(self.plain_text()?);
            } else if self.word("metadata") && matches!(self.t.get(self.i + 1), Some((Tok::P("{"), _))) {
                f.meta = Some(self.meta()?);
            } else if self.eat_word("throws") {
                let mut v = vec![self.id()?];
                while self.eat("|") {
                    v.push(self.id()?);
                }
                if self.at(",") { return Err(Fault::at(self.line(), format!("what a function throws stands between `|`\nfix: write `throws {} | ..`", v.join(" | ")))) }
                f.throws = Some(v);
            } else if self.eat_word("effects") {
                let at_most = self.eat("<=");
                self.want("{")?;
                let mut items = vec![];
                loop {
                    self.nl();
                    if self.eat("}") {
                        break;
                    }
                    let kind = self.id()?;
                    if !["read", "write", "delete", "call", "observe"].contains(&kind.as_str()) {
                        return Err(Fault::at(line, format!("`{kind}` is not an effect\nfix: use one of `read`, `write`, `delete`, `call` or `observe`")));
                    }
                    let on = if matches!(self.tok(), Tok::Id(_)) {
                        let p = self.path()?;
                        Some(if kind == "call" || kind == "observe" { p.join("::") } else { p.join(":") })
                    } else {
                        None
                    };
                    items.push((kind, on));
                    self.eat(",");
                }
                f.limit = Some(Limit { at_most, items, line });
            } else if self.word("misread") && matches!(self.t.get(self.i + 1), Some((Tok::P("("), _))) {
                // `misread (why) => NotOne { why }`: what a caller hears whose request can not be read.
                self.i += 2;
                if !exported { return Err(Fault::at(line, format!("`{}` is called from here only, and the compiler reads those calls\nfix: take `misread` out, or write `export`", f.name))) }
                let why = self.id()?;
                self.want(")")?;
                self.want("=>")?;
                self.nl();
                let e = self.expr()?;
                let params = vec![FieldX { name: why, ty: TyX::Name("String".into(), vec![], line), doc: String::new(), also: None, mutable: false, rest: false, whole: false, default: None }];
                self.ruled.push(Item::Fn(FnX { vars: vec![], name: format!("(misread {})", f.name), wire: None, event: false, exported: false, ret: None, params, description: None, meta: None, throws: None, limit: None, execution: vec![], yields: false, body: vec![St { k: StK::Throw(e), line }], line }));
            } else if self.eat_word("execution") {
                self.want("{")?;
                while !self.eat("}") {
                    let w = self.id()?;
                    if !["idempotent", "commutative", "deterministic", "in_order", "unobservable"].contains(&w.as_str()) {
                        return Err(Fault::at(line, format!("`{w}` is not a law\nfix: use one of `idempotent`, `commutative` or `deterministic`, or `in_order`, which starts no read before its turn, or `unobservable`, so that no observer hears what it was given")));
                    }
                    f.execution.push(w);
                    self.eat(",");
                }
            } else {
                break;
            }
        }
        if exported && f.description.is_none() {
            return Err(Fault::at(line, format!("`{}` is exported, so it says what it does\nfix: add a line `/// ..` above it", f.name)));
        }
        if self.std && self.eat_word("extern") {
            f.wire = Some(format!("extern {}", self.id()?));
            return Ok(f);
        }
        // `fn double(a: Int): Int = a * 2`
        let was = std::mem::replace(&mut self.yields, false);
        f.body = if self.eat("=") {
            self.nl();
            let line = self.line();
            let e = self.expr()?;
            vec![St { k: if f.ret.is_some() { StK::Return(Some(e)) } else { StK::Ex(e) }, line }]
        } else {
            self.block()?
        };
        f.body.splice(0..0, defaults);
        f.yields = std::mem::replace(&mut self.yields, was);
        Ok(f)
    }

    fn block(&mut self) -> R<Vec<St>> {
        self.want("{")?;
        let was = std::mem::replace(&mut self.no_rec, false);
        let mut v = vec![];
        loop {
            self.nl_doc();
            if self.eat("}") {
                self.no_rec = was;
                return Ok(v);
            }
            if matches!(self.tok(), Tok::End) {
                return Err(Fault::at(self.line(), "a `{` without its `}`\nfix: add a `}` at the end of the block"));
            }
            if (self.word("const") || self.word("let")) && matches!(self.t.get(self.i + 1), Some((Tok::P("{"), _))) {
                // `const { value, errors: wrong } = f(x)`
                let (line, mutable) = (self.line(), self.word("let"));
                self.i += 2;
                let mut parts = vec![];
                loop {
                    self.nl();
                    if self.eat("}") { break }
                    let field = self.id()?;
                    let name = if self.eat(":") { self.id()? } else { field.clone() };
                    parts.push((field, name));
                    self.eat(",");
                }
                self.want("=")?;
                self.nl();
                let all = format!("(parts {})", self.i);
                v.push(St { k: StK::Bind { name: all.clone(), mutable: false, ty: None, value: self.expr()? }, line });
                for (field, name) in parts { v.push(St { k: StK::Bind { name, mutable, ty: None, value: Ex { k: ExK::Field(Box::new(Ex { k: ExK::Name(all.clone()), line }), field), line } }, line }) }
            } else { v.push(self.stmt()?) }
            if !matches!(self.tok(), Tok::Nl | Tok::Doc(_) | Tok::End) && !self.at("}") {
                return Err(Fault::at(self.line(), format!("one statement on a line; found {0} after it\nfix: start a new line before {0}", self.show())));
            }
        }
    }
    fn cond(&mut self) -> R<Ex> {
        let was = std::mem::replace(&mut self.no_rec, true);
        let e = self.expr();
        self.no_rec = was;
        e
    }
    fn stmt(&mut self) -> R<St> {
        let line = self.line();
        let k = if self.word("const") || self.word("let") {
            let mutable = self.word("let");
            self.i += 1;
            let name = self.id()?;
            let ty = if self.eat(":") { Some(self.ty()?) } else { None };
            self.want("=")?;
            self.nl();
            StK::Bind { name, mutable, ty, value: self.expr()? }
        } else if self.word("using") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _))) {
            self.i += 1;
            let name = self.id()?;
            self.want("=")?;
            self.nl();
            let value = self.expr()?;
            let mut j = self.i;
            while matches!(self.t[j].0, Tok::Nl) { j += 1 }
            if !matches!(&self.t[j].0, Tok::Id(n) if n == "then") {
                return Err(Fault::at(line, format!("`using` says how `{name}` is given back\nfix: `using {name} = create() then stop({name}.id)`")));
            }
            self.i = j + 1;
            let line = self.line();
            let (body, value_) = if self.at("{") { (self.block()?, false) } else { (vec![St { k: StK::Ex(self.expr()?), line }], false) };
            StK::Using { name, value, close: Ex { k: ExK::Lambda(vec![], body, value_), line } }
        } else if self.eat_word("if") {
            self.if_rest()?
        } else if self.eat_word("for") {
            let name = self.id()?;
            if !self.eat_word("in") {
                return Err(Fault::at(line, "a loop says what it goes over\nfix: `for item in items { .. }`"));
            }
            let over = self.cond()?;
            StK::For { name, over, body: self.block()? }
        } else if self.eat_word("while") {
            let cond = self.cond()?;
            StK::While { cond, body: self.block()? }
        } else if self.eat_word("return") {
            StK::Return(if matches!(self.tok(), Tok::Nl) || self.at("}") { None } else { Some(self.expr()?) })
        } else if self.eat_word("throw") {
            StK::Throw(self.expr()?)
        } else if self.word("expect") && !matches!(self.t.get(self.i + 1), Some((Tok::P("=" | "."), _))) {
            self.i += 1;
            let e = self.expr()?;
            let p = if self.eat_word("throws") { Some(self.pat()?) } else { None };
            StK::Expect(e, p)
        } else if self.eat_word("break") {
            StK::Break
        } else if self.eat_word("continue") {
            StK::Continue
        } else {
            let e = self.expr()?;
            if self.eat("=") {
                self.nl();
                StK::Assign { to: e, value: self.expr()? }
            } else if let Some(op) = match self.tok() { Tok::P("+=") => Some("+"), Tok::P("-=") => Some("-"), Tok::P("*=") => Some("*"), Tok::P("/=") => Some("/"), Tok::P("%=") => Some("%"), _ => None } {
                // The place is there twice then, so nothing may happen in it.
                fn still(e: &Ex) -> bool { match &e.k { ExK::Name(_) | ExK::Int(_) => true, ExK::Field(a, _) => still(a), ExK::Index(a, b) | ExK::Bin(_, a, b) => still(a) && still(b), _ => false } }
                if !still(&e) { return Err(Fault::at(line, format!("`{op}=` changes a place, and there is a call in this one\nfix: `const i = ..` before it, then `list[i] {op}= ..`"))) }
                self.i += 1;
                self.nl();
                let by = self.expr()?;
                StK::Assign { to: e.clone(), value: Ex { k: ExK::Bin(op, Box::new(e), Box::new(by)), line } }
            } else {
                StK::Ex(e)
            }
        };
        Ok(St { k, line })
    }
    fn if_rest(&mut self) -> R<StK> {
        let cond = self.cond()?;
        let then = self.block()?;
        let mut other = vec![];
        if self.eat_word("else") {
            let line = self.line();
            other = if self.eat_word("if") { vec![St { k: self.if_rest()?, line }] } else { self.block()? };
        }
        Ok(StK::If { cond, then, other })
    }

    /// Goes over newlines when the next line goes on with `p`.
    /// Whether the next line starts with this word and this sign. It goes there if it does.
    fn skip_to_word(&mut self, w: &str, p: &str) -> bool {
        let mut j = self.i;
        while matches!(self.t[j].0, Tok::Nl) { j += 1 }
        let y = matches!(&self.t[j].0, Tok::Id(q) if q == w) && matches!(self.t.get(j + 1), Some((Tok::P(q), _)) if *q == p);
        if y { self.i = j }
        y
    }
    fn skip_to(&mut self, p: &str) -> bool {
        let mut j = self.i;
        while matches!(self.t[j].0, Tok::Nl) {
            j += 1
        }
        let y = matches!(self.t[j].0, Tok::P(q) if q == p);
        if y {
            self.i = j
        }
        y
    }
    fn is_lambda(&self) -> bool {
        match self.tok() {
            Tok::Id(_) => matches!(self.t.get(self.i + 1), Some((Tok::P("=>"), _))),
            Tok::P("(") => {
                let (mut d, mut j) = (0, self.i);
                loop {
                    match &self.t[j].0 {
                        Tok::P("(") => d += 1,
                        Tok::P(")") => {
                            d -= 1;
                            if d == 0 {
                                return matches!(self.t.get(j + 1), Some((Tok::P("=>"), _)));
                            }
                        }
                        Tok::End => return false,
                        _ => {}
                    }
                    j += 1;
                }
            }
            _ => false,
        }
    }
    fn lambda(&mut self) -> R<Ex> {
        let line = self.line();
        let mut params = vec![];
        if self.eat("(") {
            while !self.eat(")") {
                let n = self.id()?;
                let t = if self.eat(":") { Some(self.ty()?) } else { None };
                params.push((n, t));
                self.eat(",");
            }
        } else {
            params.push((self.id()?, None));
        }
        self.want("=>")?;
        self.nl();
        let (body, value) = self.arrow_body()?;
        Ok(Ex { k: ExK::Lambda(params, body, value), line })
    }
    /// `{ name: ..` and `{ name, ..` start a record: no statement starts so.
    fn is_record(&self) -> bool {
        let mut rest = self.t[self.i + 1..].iter().map(|t| &t.0).filter(|t| !matches!(t, Tok::Nl));
        matches!((rest.next(), rest.next()), (Some(Tok::Id(_) | Tok::Str(..)), Some(Tok::P(":" | ","))) | (Some(Tok::P("..")), _))
    }
    /// After `=>`: a `{` is a block or a record; anything else is a value.
    fn arrow_body(&mut self) -> R<(Vec<St>, bool)> {
        let line = self.line();
        if self.at("{") && !self.is_record() {
            return Ok((self.block()?, false));
        }
        if self.word("throw") || self.word("return") || self.word("break") || self.word("continue") {
            return Ok((vec![self.stmt()?], false));
        }
        let was = std::mem::replace(&mut self.no_rec, false);
        let e = self.expr()?;
        self.no_rec = was;
        Ok((vec![St { k: StK::Ex(e), line }], true))
    }
    pub fn expr(&mut self) -> R<Ex> {
        if self.is_lambda() {
            return self.lambda();
        }
        let line = self.line();
        let mut e = self.watched()?;
        while self.skip_to("|>") {
            self.i += 1;
            self.nl();
            let f = if self.is_lambda() { self.lambda()? } else { self.watched()? };
            e = Ex { k: ExK::Pipe(Box::new(e), Box::new(f)), line };
        }
        if self.skip_to("?>") {
            self.i += 1;
            self.nl();
            self.want("{")?;
            let mut arms = vec![];
            loop {
                self.nl();
                if self.eat("}") {
                    break;
                }
                let line = self.line();
                // `"a" | "b" => ..` is an arm for each.
                let mut pats = vec![self.pat()?];
                while self.skip_to("|") { self.i += 1; self.nl(); pats.push(self.pat()?); }
                let guard = if self.eat_word("if") { Some(self.logical()?) } else { None };
                self.want("=>")?;
                self.nl();
                let (body, value) = self.arrow_body()?;
                let last = pats.pop().unwrap();
                arms.extend(pats.into_iter().map(|pat| Arm { pat, guard: guard.clone(), body: body.clone(), value, line }));
                arms.push(Arm { pat: last, guard, body, value, line });
                self.eat(",");
            }
            e = Ex { k: ExK::Match(Box::new(e), arms), line };
            // `x ?> { .. } == 3`: on this line it goes on as with any other value.
            while let Tok::P(p) = *self.tok() {
                let Some(level) = OPS.iter().position(|l| l.contains(&p)) else { break };
                self.i += 1;
                self.nl();
                let b = self.bin(level + 1)?;
                e = Ex { k: if p == ".." { ExK::Range(Box::new(e), Box::new(b)) } else { ExK::Bin(p, Box::new(e), Box::new(b)) }, line };
            }
        }
        Ok(e)
    }
    fn pat(&mut self) -> R<Pat> {
        let line = self.line();
        let neg = self.eat("-");
        match self.tok().clone() {
            Tok::Int(n) => {
                self.i += 1;
                Ok(Pat::Int(if neg { -n } else { n }))
            }
            Tok::Str(_) => Ok(Pat::Text(self.plain_text()?)),
            Tok::Id(mut n) => {
                self.i += 1;
                // `Payment.Cash`: the value says which enum it is, so the name before the point is for the reader.
                if n.starts_with(|c: char| c.is_uppercase()) && self.eat(".") { n = self.id()? }
                match n.as_str() {
                    "_" => return Ok(Pat::Any),
                    "true" | "false" => return Ok(Pat::Bool(n == "true")),
                    _ => {}
                }
                if self.eat("(") {
                    let mut v = vec![];
                    while !self.eat(")") {
                        v.push(self.pat()?);
                        self.eat(",");
                    }
                    return Ok(Pat::Variant(n, v));
                }
                if self.eat("{") {
                    let mut v = vec![];
                    self.nl();
                    while !self.eat("}") {
                        let field = self.id()?;
                        let what = if self.eat(":") { self.pat()? } else { Pat::Bind(field.clone()) };
                        v.push((field, what));
                        self.eat(",");
                        self.nl();
                    }
                    return Ok(Pat::Fields(n, v));
                }
                Ok(if n.starts_with(|c: char| c.is_uppercase()) { Pat::Variant(n, vec![]) } else { Pat::Bind(n) })
            }
            _ => Err(Fault::at(line, format!("expected a pattern, found {}\nfix: write what to match: a value, `Some(x)`, `Variant {{ field }}`, a name, or `_` for the rest", self.show()))),
        }
    }
    fn logical(&mut self) -> R<Ex> {
        self.bin(0)
    }
    fn bin(&mut self, level: usize) -> R<Ex> {
        if level == OPS.len() {
            return self.prefix();
        }
        let mut a = self.bin(level + 1)?;
        while let Tok::P(p) = *self.tok() {
            if !OPS[level].contains(&p) {
                break;
            }
            let line = self.line();
            self.i += 1;
            self.nl();
            let b = self.bin(level + 1)?;
            a = Ex { k: if p == ".." { ExK::Range(Box::new(a), Box::new(b)) } else { ExK::Bin(p, Box::new(a), Box::new(b)) }, line };
        }
        Ok(a)
    }
    fn prefix(&mut self) -> R<Ex> {
        let line = self.line();
        if self.eat("!") {
            return Ok(Ex { k: ExK::Not(Box::new(self.prefix()?)), line });
        }
        if self.eat("-") {
            return Ok(match self.prefix()? {
                Ex { k: ExK::Int(n), .. } => Ex { k: ExK::Int(-n), line },
                Ex { k: ExK::Float(n), .. } => Ex { k: ExK::Float(-n), line },
                e => Ex { k: ExK::Neg(Box::new(e)), line },
            });
        }
        if self.word("mut") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _))) {
            self.i += 1;
            return Ok(Ex { k: ExK::Mut(Box::new(self.postfix()?)), line });
        }
        if self.word("with") && matches!(self.t.get(self.i + 1), Some((Tok::Id(_), _))) {
            self.i += 1;
            let what = self.postfix()?;
            self.want("=")?;
            self.nl();
            let by = self.observer()?;
            return Ok(Ex { k: ExK::With(Box::new(what), Box::new(by)), line });
        }
        if self.word("yield") {
            self.i += 1;
            self.yields = true;
            return Ok(Ex { k: ExK::Yield(Box::new(self.expr()?)), line });
        }
        if self.word("spawn") {
            self.i += 1;
            let body = if self.at("{") { self.block()? } else {
                let e = self.postfix()?;
                if !matches!(e.k, ExK::Call(..)) { return Err(Fault::at(line, "`spawn` starts a call\nfix: `const a = spawn scan(repo)`, or `spawn { .. }` for more than one line")) }
                vec![St { k: StK::Ex(e), line }]
            };
            let value = body.len() == 1 && matches!(body[0].k, StK::Ex(_));
            return Ok(Ex { k: ExK::Spawn(Box::new(Ex { k: ExK::Lambda(vec![], body, value), line })), line });
        }
        self.postfix()
    }
    fn args(&mut self) -> R<Vec<Ex>> {
        let was = std::mem::replace(&mut self.no_rec, false);
        let mut v = vec![];
        let mut named: Vec<(String, Ex)> = vec![];
        let first = self.line();
        loop {
            self.nl();
            if self.eat(")") {
                self.no_rec = was;
                if !named.is_empty() {
                    v.push(Ex { k: ExK::Rec(Some(ARGS.into()), named), line: first });
                }
                return Ok(v);
            }
            if let (Tok::Id(n), Some((Tok::P(":"), _))) = (self.tok().clone(), self.t.get(self.i + 1)) {
                self.i += 2;
                self.nl();
                named.push((n, self.expr()?));
            } else if named.is_empty() {
                v.push(self.expr()?);
            } else if let (Tok::Id(n), Some((Tok::P("," | ")") | Tok::Nl, _))) = (self.tok().clone(), self.t.get(self.i + 1)) {
                // As in a record: `f(kind: "a", sku)` is `f(kind: "a", sku: sku)`.
                let line = self.line();
                self.i += 1;
                named.push((n.clone(), Ex { k: ExK::Name(n), line }));
            } else {
                return Err(Fault::at(self.line(), "after an argument with a name, each one has its name\nfix: `reserve(sku: \"tea\", qty: 2)`"));
            }
            self.nl();
            if !self.at(")") {
                self.want(",")?;
            }
        }
    }
    fn postfix(&mut self) -> R<Ex> {
        let mut e = self.primary()?;
        loop {
            let line = self.line();
            if self.eat("(") {
                e = Ex { k: ExK::Call(Box::new(e), self.args()?), line };
            } else if self.at("[") {
                self.i += 1;
                self.nl();
                let i = self.expr()?;
                self.nl();
                self.want("]")?;
                e = Ex { k: ExK::Index(Box::new(e), Box::new(i)), line };
            } else if matches!(e.k, ExK::Call(..)) && self.word("with") && matches!(self.t.get(self.i + 1), Some((Tok::P("{"), _))) {
                self.i += 2;
                e = Ex { k: ExK::Under(Box::new(e), self.rec_fields()?), line };
            } else if self.eat("?") {
                e = Ex { k: ExK::Try(Box::new(e)), line };
            } else if self.skip_to(".") {
                self.i += 1;
                e = Ex { k: ExK::Field(Box::new(e), self.id()?), line };
                // `Payment.Card { last4: "1234" }`
                if !self.no_rec && self.at("{") && matches!(&e.k, ExK::Field(a, n) if n.starts_with(|c: char| c.is_uppercase()) && matches!(&a.k, ExK::Name(t) if t.starts_with(|c: char| c.is_uppercase()))) {
                    self.i += 1;
                    let given = Ex { k: ExK::Rec(Some(ARGS.into()), self.rec_fields()?), line };
                    e = Ex { k: ExK::Call(Box::new(e), vec![given]), line };
                }
                // `body.read<Order>()`: the type stands as the parameter of a lambda without a body.
                if matches!(&e.k, ExK::Field(_, n) if n == "read" || n == "misread") && self.at("<") {
                    let was = self.i;
                    self.i += 1;
                    match self.ty() {
                        Ok(t) if self.eat(">") && self.eat("(") => {
                            self.want(")")?;
                            e = Ex { k: ExK::Call(Box::new(e), vec![Ex { k: ExK::Lambda(vec![("it".into(), Some(t))], vec![], false), line }]), line };
                        }
                        _ => self.i = was,
                    }
                }
            } else {
                return Ok(e);
            }
        }
    }
    fn path(&mut self) -> R<Vec<String>> {
        let mut p = vec![self.id()?];
        // A worker's name can have a `-`: `iii-observability::ui`.
        while self.eat("::") {
            p.push(self.id()?);
        }
        Ok(p)
    }
    fn rec_fields(&mut self) -> R<Vec<(String, Ex)>> {
        let was = std::mem::replace(&mut self.no_rec, false);
        let mut v = vec![];
        loop {
            self.nl();
            if self.eat("}") {
                self.no_rec = was;
                return Ok(v);
            }
            let line = self.line();
            if self.eat("..") {
                if !v.is_empty() { return Err(Fault::at(line, "`..value` gives the fields that are not written, so it comes first\nfix: `User { ..user, name: \"Ada\" }`")) }
                v.push((REST.into(), self.prefix()?));
                self.nl();
                if !self.at("}") { self.want(",")? }
                continue;
            }
            // Json has keys that are no names: `{ "input.scope": .. }`.
            let n = if matches!((self.tok(), self.t.get(self.i + 1)), (Tok::Str(..), Some((Tok::P(":"), _)))) { self.plain_text()? } else { self.id()? };
            let e = if self.eat(":") {
                self.nl();
                self.expr()?
            } else {
                Ex { k: ExK::Name(n.clone()), line }
            };
            v.push((n, e));
            self.nl();
            if !self.at("}") {
                self.want(",")?;
            }
        }
    }
    /// `if c { a } else { b }` where a value is wanted: a match on the condition.
    fn if_value(&mut self, line: Line) -> R<Ex> {
        let cond = self.cond()?;
        let yes = self.block()?;
        self.nl();
        if !self.eat_word("else") {
            return Err(Fault::at(self.line(), "an `if` that gives a value needs an `else`\nfix: add `else { .. }` with the value for the other case"));
        }
        let no = if self.eat_word("if") { let l = self.line(); vec![St { k: StK::Ex(self.if_value(l)?), line: l }] } else { self.block()? };
        Ok(either(cond, yes, no, line))
    }
    fn primary(&mut self) -> R<Ex> {
        let line = self.line();
        let k = match self.tok().clone() {
            Tok::Int(n) => {
                self.i += 1;
                ExK::Int(n)
            }
            Tok::Float(n) => {
                self.i += 1;
                ExK::Float(n)
            }
            Tok::Str(parts) => {
                self.i += 1;
                let mut v = vec![];
                for p in parts {
                    v.push(match p {
                        Part::Lit(s) => TextX::Lit(s),
                        Part::Code(t) => TextX::Ex(Parser::new(t).expr()?),
                    });
                }
                ExK::Text(v)
            }
            Tok::Id(n) if n == "if" => {
                self.i += 1;
                return self.if_value(line);
            }
            Tok::Id(n) if matches!(&*n, "return" | "const" | "let" | "throw" | "while" | "break" | "continue" | "export" | "import") => return Err(Fault::at(line, format!("a value has to stand before `{n}`\nfix: write what was meant, or take out what waits for it"))),
            Tok::Id(n) => {
                let p = self.path()?;
                if p.len() == 2 && self.at("{") && !self.no_rec && p.iter().all(|n| n.starts_with(|c: char| c.is_uppercase())) {
                    self.i += 1;
                    let given = Ex { k: ExK::Rec(Some(ARGS.into()), self.rec_fields()?), line };
                    ExK::Call(Box::new(Ex { k: ExK::Path(p), line }), vec![given])
                } else if p.len() > 1 {
                    ExK::Path(p)
                } else if n == "true" || n == "false" {
                    ExK::Bool(n == "true")
                } else if n.starts_with(|c: char| c.is_uppercase()) && self.at("{") && !self.no_rec {
                    self.i += 1;
                    ExK::Rec(Some(n), self.rec_fields()?)
                } else {
                    ExK::Name(n)
                }
            }
            Tok::P("(") => {
                self.i += 1;
                let was = std::mem::replace(&mut self.no_rec, false);
                self.nl();
                let e = self.expr()?;
                self.nl();
                self.no_rec = was;
                self.want(")")?;
                return Ok(e);
            }
            Tok::P("[") => {
                self.i += 1;
                let was = std::mem::replace(&mut self.no_rec, false);
                let mut v = vec![];
                loop {
                    self.nl();
                    if self.eat("]") {
                        break;
                    }
                    v.push(self.expr()?);
                    self.nl();
                    if !self.at("]") {
                        self.want(",")?;
                    }
                }
                self.no_rec = was;
                ExK::List(v)
            }
            Tok::P("{") if !self.no_rec => {
                self.i += 1;
                ExK::Rec(None, self.rec_fields()?)
            }
            _ => return Err(Fault::at(line, format!("expected a value, found {0}\nfix: put a value before {0}, or take {0} out", self.show()))),
        };
        Ok(Ex { k, line })
    }
}

fn either(cond: Ex, yes: Vec<St>, no: Vec<St>, line: Line) -> Ex {
    let arm = |pat, body: Vec<St>| Arm { pat: Pat::Bool(pat), guard: None, line: body.last().map_or(line, |s| s.line), body, value: false };
    Ex { k: ExK::Match(Box::new(cond), vec![arm(true, yes), arm(false, no)]), line }
}
/// A block where a value is wanted: what its last line gives, also out of an `if` with its `else`.
pub fn last_value(b: &[St]) -> Option<(&[St], Ex)> {
    let (last, before) = b.split_last()?;
    match &last.k {
        StK::Ex(e) => Some((before, e.clone())),
        StK::If { cond, then, other } if !other.is_empty() && last_value(then).or(last_value(other)).is_some() => Some((before, either(cond.clone(), then.clone(), other.clone(), last.line))),
        _ => None,
    }
}
