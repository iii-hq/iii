// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! What a statement with no plan does, from its text in the ledger of the server
//! (`pg_stat_statements`).
//!
//! ```text
//! SELECT, INSERT, UPDATE, DELETE, MERGE   the server gives a plan: this file is not asked
//! BEGIN, SET, FETCH ...                   nothing: no table
//! TRUNCATE, COPY, CREATE TABLE ...        a rule: the tables in the text
//! all others                              no rule: the step is not complete
//! ```
//!
//! It is no SQL parser. It reads the words of a few short forms, and a text that it does not
//! read to the end has no rule.

/// The most bytes of a name in the server, which cuts a longer one.
const NAME_MAX: usize = 63;

/// The name of a table in a text.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Name {
    /// None: the first schema of `search_path` that has it.
    pub schema: Option<String>,
    pub name: String,
}

/// What a statement with no plan does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// It reads and changes no table.
    Nothing,
    /// `DECLARE`: the plan of its query comes when the cursor ends.
    Cursor,
    Create {
        table: Name,
        /// Only the session has it.
        temporary: bool,
        /// `CREATE TABLE ... AS`, `SELECT ... INTO`: its query has a plan.
        query: bool,
    },
    Drop(Vec<Name>),
    /// `COPY ... TO`.
    Read(Name),
    /// `COPY ... FROM`, `CREATE INDEX`.
    Write(Name),
    Truncate {
        tables: Vec<Name>,
        cascade: bool,
    },
    /// Its statements are in the ledger too.
    Call,
    None,
}

/// What the check keeps of a statement: no text of the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Statement {
    /// `DROP INDEX`, for the author.
    pub kind: String,
    pub rule: Rule,
    /// The functions that it calls.
    pub functions: Vec<String>,
    /// It names no table: `SELECT 1`, or an expression of PL/pgSQL.
    pub expression: bool,
    /// An `INSERT`, `UPDATE` or `DELETE` that names no other table.
    pub change: bool,
    /// A `MERGE` that can insert or update, and that can delete.
    pub merges: [bool; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    /// A word with no quotes, in lower case.
    Word(String),
    Quoted(String),
    Mark(u8),
    /// A value, or a parameter.
    Value,
}

/// The first words of the statements that touch no table.
const NOTHING: &[&str] = &[
    "abort",
    "begin",
    "close",
    "commit",
    "deallocate",
    "discard",
    "end",
    "fetch",
    "listen",
    "lock",
    "move",
    "prepare",
    "release",
    "reset",
    "rollback",
    "savepoint",
    "set",
    "show",
    "start",
    "unlisten",
];

/// The other first words that the check gives to the author.
const KINDS: &[&str] = &[
    "alter", "analyze", "call", "cluster", "comment", "copy", "create", "declare", "delete", "do",
    "drop", "explain", "grant", "import", "insert", "merge", "notify", "reassign", "refresh",
    "reindex", "revoke", "security", "select", "table", "truncate", "update", "vacuum", "values",
    "with",
];

/// What `ALTER`, `CREATE` and `DROP` name.
const OBJECTS: &[&str] = &[
    "aggregate",
    "cast",
    "collation",
    "conversion",
    "database",
    "default",
    "domain",
    "event",
    "extension",
    "foreign",
    "function",
    "group",
    "index",
    "language",
    "materialized",
    "operator",
    "policy",
    "procedure",
    "publication",
    "role",
    "routine",
    "rule",
    "schema",
    "sequence",
    "server",
    "statistics",
    "subscription",
    "table",
    "tablespace",
    "text",
    "trigger",
    "type",
    "user",
    "view",
];

impl Statement {
    /// Reads the text of the ledger. `None`: the server did not keep it.
    pub fn of(text: Option<&str>) -> Statement {
        let Some(tokens) = text.and_then(tokens) else {
            return Statement {
                kind: "a statement that the check cannot read".into(),
                rule: Rule::None,
                functions: Vec::new(),
                expression: false,
                change: false,
                merges: [true, true],
            };
        };
        let has = |words: &[&str]| {
            tokens
                .iter()
                .any(|token| matches!(token, Token::Word(word) if words.contains(&word.as_str())))
        };
        let after_then = |words: &[&str]| {
            tokens.windows(2).any(|two| match two {
                [Token::Word(then), Token::Word(word)] => {
                    then == "then" && words.contains(&word.as_str())
                }
                _ => false,
            })
        };
        let functions = tokens.windows(2).filter_map(|two| match two {
            [Token::Word(name) | Token::Quoted(name), Token::Mark(b'(')] => Some(name.clone()),
            _ => None,
        });
        Statement {
            kind: kind(&tokens),
            rule: Words(&tokens).rule().unwrap_or(Rule::None),
            functions: functions.collect(),
            expression: !has(&["table", "with", "insert", "update", "delete", "merge"])
                && !(has(&["select"]) && has(&["from"])),
            change: change(&tokens),
            merges: [after_then(&["insert", "update"]), after_then(&["delete"])],
        }
    }
}

/// An `INSERT`, `UPDATE` or `DELETE` with no word that names another table.
fn change(tokens: &[Token]) -> bool {
    let words = || {
        tokens.iter().filter_map(|token| match token {
            Token::Word(word) => Some(word.as_str()),
            _ => None,
        })
    };
    let first = words().next().unwrap_or_default();
    let froms = words().filter(|word| *word == "from").count();
    matches!(first, "insert" | "update" | "delete")
        && froms == usize::from(first == "delete")
        && !words().any(|word| matches!(word, "select" | "table" | "using" | "join" | "with"))
}

/// The name of the statement, of words that Postgres has and the worker did not make.
fn kind(tokens: &[Token]) -> String {
    let known = |words: &'static [&'static str], token: &Token| match token {
        Token::Word(word) => words.iter().find(|known| *known == word).copied(),
        _ => None,
    };
    let Some(first) = tokens.first().and_then(|token| known(KINDS, token)) else {
        return "a statement of another kind".into();
    };
    let object = matches!(first, "alter" | "create" | "drop")
        .then(|| tokens.iter().find_map(|token| known(OBJECTS, token)))
        .flatten()
        .map(|object| match object {
            "materialized" => "materialized view",
            object => object,
        });
    [Some(first), object]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// The words that are still to read.
struct Words<'a>(&'a [Token]);

impl Words<'_> {
    fn word(&mut self, word: &str) -> bool {
        let found = matches!(self.0.first(), Some(Token::Word(first)) if first == word);
        self.skip(found)
    }

    fn mark(&mut self, mark: u8) -> bool {
        let found = self.0.first() == Some(&Token::Mark(mark));
        self.skip(found)
    }

    fn skip(&mut self, found: bool) -> bool {
        if found {
            self.0 = &self.0[1..];
        }
        found
    }

    /// `IF EXISTS`, `IF NOT EXISTS`.
    fn if_exists(&mut self) {
        if self.word("if") {
            self.word("not");
            self.word("exists");
        }
    }

    /// `orders`, `shop.orders`, `"Order Lines"`.
    fn name(&mut self) -> Option<Name> {
        let mut parts = Vec::new();
        loop {
            match self.0.first()? {
                Token::Word(name) | Token::Quoted(name) => parts.push(cut(name).to_string()),
                _ => return None,
            }
            self.0 = &self.0[1..];
            if !self.mark(b'.') {
                break;
            }
        }
        let name = parts.pop()?;
        Some(Name {
            schema: parts.pop(),
            name,
        })
    }

    fn names(&mut self) -> Option<Vec<Name>> {
        let mut out = Vec::new();
        loop {
            self.word("only");
            out.push(self.name()?);
            self.mark(b'*');
            if !self.mark(b',') {
                return Some(out);
            }
        }
    }

    /// The words out of all parentheses, from here.
    fn outer(&self) -> Vec<&str> {
        let mut depth = 0usize;
        let mut out = Vec::new();
        for token in self.0 {
            match token {
                Token::Mark(b'(') => depth += 1,
                Token::Mark(b')') => depth = depth.saturating_sub(1),
                Token::Word(word) if depth == 0 => out.push(word.as_str()),
                _ => {}
            }
        }
        out
    }

    /// `TEMP`, `UNLOGGED` and so on before `TABLE`. True: a temporary table.
    fn temporary(&mut self) -> bool {
        let _ = self.word("global") || self.word("local");
        let temporary = self.word("temp") || self.word("temporary");
        self.word("unlogged");
        temporary
    }

    /// None: a form that has no rule.
    fn rule(&mut self) -> Option<Rule> {
        if NOTHING.iter().any(|word| self.word(word)) {
            return Some(Rule::Nothing);
        }
        if self.word("declare") {
            return Some(Rule::Cursor);
        }
        if self.word("call") {
            return Some(Rule::Call);
        }
        if self.word("copy") {
            return self.copy();
        }
        if self.word("truncate") {
            self.word("table");
            let tables = self.names()?;
            if self.word("restart") || self.word("continue") {
                self.word("identity");
            }
            let cascade = self.word("cascade");
            self.word("restrict");
            return self
                .0
                .is_empty()
                .then_some(Rule::Truncate { tables, cascade });
        }
        if self.word("drop") {
            if !self.word("table") {
                return None;
            }
            self.if_exists();
            let tables = self.names()?;
            self.word("restrict");
            return self.0.is_empty().then_some(Rule::Drop(tables));
        }
        if self.word("create") {
            return self.create();
        }
        if self.word("select") || self.word("with") {
            return self.select_into();
        }
        None
    }

    fn copy(&mut self) -> Option<Rule> {
        // `COPY (SELECT ...) TO`: the query is in the ledger too.
        if self.0.first() == Some(&Token::Mark(b'(')) {
            return Some(Rule::Nothing);
        }
        let name = self.name()?;
        match self.outer().first() {
            Some(&"to") => Some(Rule::Read(name)),
            Some(&"from") => Some(Rule::Write(name)),
            _ => None,
        }
    }

    fn create(&mut self) -> Option<Rule> {
        let unique = self.word("unique");
        if self.word("index") {
            // `[CONCURRENTLY] [IF NOT EXISTS] [name] ON [ONLY] table`
            while !self.word("on") {
                self.skip(!self.0.is_empty()).then_some(())?;
            }
            self.word("only");
            return Some(Rule::Write(self.name()?));
        }
        let temporary = self.temporary();
        if unique || !self.word("table") {
            return None;
        }
        self.if_exists();
        let table = self.name()?;
        Some(Rule::Create {
            temporary: temporary || table.schema.as_deref() == Some("pg_temp"),
            query: self.outer().contains(&"as"),
            table,
        })
    }

    fn select_into(&mut self) -> Option<Rule> {
        let mut depth = 0usize;
        loop {
            if depth == 0 && self.word("into") {
                let temporary = self.temporary();
                self.word("table");
                return Some(Rule::Create {
                    table: self.name()?,
                    temporary,
                    query: true,
                });
            }
            match self.0.first()? {
                Token::Mark(b'(') => depth += 1,
                Token::Mark(b')') => depth = depth.saturating_sub(1),
                _ => {}
            }
            self.0 = &self.0[1..];
        }
    }
}

/// A name as the server cuts it.
fn cut(name: &str) -> &str {
    let mut end = name.len().min(NAME_MAX);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Whether each text, name in quotes and comment of `text` has its end in it. False also when a
/// setting says where one ends.
pub fn is_closed(text: &str) -> bool {
    tokens(text).is_some()
}

/// The tokens of a text. None: it has a part whose end depends on a setting, or no end.
fn tokens(text: &str) -> Option<Vec<Token>> {
    let bytes = text.as_bytes();
    let at = |at: usize| bytes.get(at).copied().unwrap_or_default();
    let starts_word = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_' || byte >= 0x80;
    let in_word = |byte: u8| starts_word(byte) || byte.is_ascii_digit() || byte == b'$';
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        match bytes[i] {
            byte if byte.is_ascii_whitespace() || byte == 0x0b => i += 1,
            b'-' if at(i + 1) == b'-' => {
                while i < bytes.len() && !matches!(bytes[i], b'\n' | b'\r') {
                    i += 1;
                }
            }
            b'/' if at(i + 1) == b'*' => {
                let mut depth = 0usize;
                loop {
                    match (at(i), at(i + 1)) {
                        (b'/', b'*') => (depth, i) = (depth + 1, i + 2),
                        (b'*', b'/') => (depth, i) = (depth - 1, i + 2),
                        _ if i >= bytes.len() => return None,
                        _ => i += 1,
                    }
                    if depth == 0 {
                        break;
                    }
                }
            }
            b'\'' => {
                i = quoted(bytes, i)?;
                // A backslash can hide the end of the text: the setting of the session says it.
                if bytes[start..i].contains(&b'\\') {
                    return None;
                }
                out.push(Token::Value);
            }
            b'"' => {
                i = quoted(bytes, i)?;
                out.push(Token::Quoted(text[start + 1..i - 1].replace("\"\"", "\"")));
            }
            b'$' if at(i + 1) == b'$' || starts_word(at(i + 1)) => {
                i += 1;
                while in_word(at(i)) && at(i) != b'$' {
                    i += 1;
                }
                if at(i) != b'$' {
                    return None;
                }
                let tag = &text[start..=i];
                i += 1 + text[i + 1..].find(tag)? + tag.len();
                out.push(Token::Value);
            }
            b'$' | b'0'..=b'9' => {
                i += 1;
                while in_word(at(i)) || (at(i) == b'.' && at(i + 1) != b'.') {
                    i += 1;
                }
                out.push(Token::Value);
            }
            byte if starts_word(byte) => {
                while in_word(at(i)) {
                    i += 1;
                }
                match (&bytes[start..i], at(i), at(i + 1)) {
                    // `U&"..."` has escapes.
                    (b"u" | b"U", b'&', b'\'' | b'"') => return None,
                    (b"e" | b"E", b'\'', _) => {
                        i = escaped(bytes, i)?;
                        out.push(Token::Value);
                    }
                    _ => out.push(Token::Word(text[start..i].to_ascii_lowercase())),
                }
            }
            byte => {
                out.push(Token::Mark(byte));
                i += 1;
            }
        }
    }
    Some(out)
}

/// The place after a text or a name in quotes: a quote in it is there two times.
fn quoted(bytes: &[u8], start: usize) -> Option<usize> {
    let quote = bytes[start];
    let mut i = start + 1;
    loop {
        if *bytes.get(i)? != quote {
            i += 1;
        } else if bytes.get(i + 1) == Some(&quote) {
            i += 2;
        } else {
            return Some(i + 1);
        }
    }
}

/// The place after a text of the form `E'...'`: a backslash takes the next byte with it.
fn escaped(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    loop {
        match (bytes.get(i)?, bytes.get(i + 1)) {
            (b'\\', _) | (b'\'', Some(b'\'')) => i += 2,
            (b'\'', _) => return Some(i + 1),
            _ => i += 1,
        }
    }
}

/// The functions that an expression of a plan calls: each word before a `(`, also one in a
/// value.
pub fn called(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices('(').filter_map(|(at, _)| {
        let before = text[..at].trim_end_matches('"');
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
        let name = &before[before.trim_end_matches(word).len()..];
        (!name.is_empty()).then_some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(text: &str) -> Rule {
        Statement::of(Some(text)).rule
    }

    fn name(text: &str) -> Name {
        match text.split_once('.') {
            Some((schema, name)) => Name {
                schema: Some(schema.into()),
                name: name.into(),
            },
            None => Name {
                schema: None,
                name: text.into(),
            },
        }
    }

    #[test]
    fn a_statement_that_touches_no_table() {
        for text in [
            "BEGIN",
            "start transaction isolation level serializable",
            "COMMIT",
            "/* a /* nested */ note */ ROLLBACK -- the end",
            "SET LOCAL work_mem = '1MB'",
            "SHOW $1",
            "FETCH ALL FROM c",
            "DEALLOCATE $1",
            "DISCARD ALL",
            "LOCK TABLE orders",
            "COPY (SELECT * FROM orders) TO STDOUT",
        ] {
            assert_eq!(rule(text), Rule::Nothing, "{text}");
        }
    }

    #[test]
    fn a_statement_with_a_rule_gives_its_tables() {
        let truncate = |tables: &[&str], cascade| Rule::Truncate {
            tables: tables.iter().map(|table| name(table)).collect(),
            cascade,
        };
        let create = |table: &str, temporary, query| Rule::Create {
            table: name(table),
            temporary,
            query,
        };
        for (text, expected) in [
            ("TRUNCATE orders", truncate(&["orders"], false)),
            (
                "truncate table only Orders *, shop . stock restart identity cascade",
                truncate(&["orders", "shop.stock"], true),
            ),
            (
                "TRUNCATE \"Order \"\"Lines\"\"\" RESTRICT",
                truncate(&["Order \"Lines\""], false),
            ),
            ("COPY orders TO STDOUT", Rule::Read(name("orders"))),
            (
                "COPY shop.orders (id, \"to\") FROM STDIN WITH (FORMAT csv)",
                Rule::Write(name("shop.orders")),
            ),
            (
                "CREATE TABLE IF NOT EXISTS orders (id int GENERATED ALWAYS AS (1) STORED)",
                create("orders", false, false),
            ),
            (
                "CREATE UNLOGGED TABLE shop.a PARTITION OF b DEFAULT",
                create("shop.a", false, false),
            ),
            ("CREATE TEMP TABLE t (id int)", create("t", true, false)),
            (
                "CREATE TABLE pg_temp.t (id int)",
                create("pg_temp.t", true, false),
            ),
            (
                "CREATE TABLE copy (id, n) WITH (fillfactor = 70) AS SELECT 1, 2",
                create("copy", false, true),
            ),
            (
                "CREATE LOCAL TEMPORARY TABLE t ON COMMIT DROP AS SELECT 1",
                create("t", true, true),
            ),
            (
                "SELECT count(*), (SELECT 1) INTO TABLE copy FROM orders",
                create("copy", false, true),
            ),
            (
                "WITH a AS (SELECT 1) SELECT * INTO TEMP copy FROM a",
                create("copy", true, true),
            ),
            (
                "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS i ON ONLY shop.orders USING btree (id)",
                Rule::Write(name("shop.orders")),
            ),
            (
                "CREATE INDEX ON orders (lower(id))",
                Rule::Write(name("orders")),
            ),
            (
                "DROP TABLE IF EXISTS a, shop.b",
                Rule::Drop(vec![name("a"), name("shop.b")]),
            ),
            (
                r"COPY t FROM STDIN (DELIMITER E'\t', NULL e'\'''', QUOTE '''')",
                Rule::Write(name("t")),
            ),
            ("DECLARE c CURSOR FOR SELECT 1", Rule::Cursor),
            ("CALL p($1)", Rule::Call),
        ] {
            assert_eq!(rule(text), expected, "{text}");
        }
        // The server cuts a long name.
        let long = "é".repeat(40);
        assert_eq!(
            rule(&format!("COPY {long} TO STDOUT")),
            Rule::Read(name(&"é".repeat(31)))
        );
    }

    #[test]
    fn a_statement_with_no_rule_gives_its_kind_and_no_text() {
        for (text, kind) in [
            ("DROP INDEX secret_i", "DROP INDEX"),
            ("DROP TABLE secret CASCADE", "DROP TABLE"),
            ("TRUNCATE secret, (secret)", "TRUNCATE"),
            ("ALTER TABLE secret DISABLE TRIGGER USER", "ALTER TABLE"),
            ("CREATE OR REPLACE FUNCTION secret() ...", "CREATE FUNCTION"),
            (
                "CREATE MATERIALIZED VIEW secret AS SELECT 1",
                "CREATE MATERIALIZED VIEW",
            ),
            ("CREATE secret", "CREATE"),
            ("DO $$ BEGIN DELETE FROM secret; END $$", "DO"),
            ("NOTIFY secret, 'secret'", "NOTIFY"),
            ("EXPLAIN ANALYZE SELECT 1", "EXPLAIN"),
            ("SELECT * FROM secret", "SELECT"),
            ("SECRET", "a statement of another kind"),
            ("", "a statement of another kind"),
            // The end of these depends on a setting, or is not there.
            (
                r"TRUNCATE a /* 'x\' */ , 'x\'",
                "a statement that the check cannot read",
            ),
            (
                r"COPY t FROM STDIN (DELIMITER E'\')",
                "a statement that the check cannot read",
            ),
            (
                r#"TRUNCATE U&"\0061""#,
                "a statement that the check cannot read",
            ),
            (
                "TRUNCATE a /* /* */",
                "a statement that the check cannot read",
            ),
            (
                "DO $x$ BEGIN END $y$",
                "a statement that the check cannot read",
            ),
        ] {
            let statement = Statement::of(Some(text));
            assert_eq!(
                (statement.rule, statement.kind.as_str()),
                (Rule::None, kind),
                "{text}"
            );
        }
        assert_eq!(Statement::of(None).rule, Rule::None);
    }

    #[test]
    fn the_words_of_a_statement_that_failed() {
        for (text, expression, change) in [
            ("y := $1 + length(current_user)", true, false),
            ("$1", true, false),
            ("SELECT f($1)", true, false),
            ("x IS DISTINCT FROM y", true, false),
            ("(SELECT n FROM a)::int", false, false),
            (
                "INSERT INTO a (\"select\") VALUES ($1) RETURNING id",
                false,
                true,
            ),
            ("INSERT INTO a SELECT * FROM b", false, false),
            ("INSERT INTO a TABLE b", false, false),
            ("UPDATE a SET n = $1 WHERE id = $2", false, true),
            ("UPDATE a SET n = b.n FROM b", false, false),
            ("DELETE FROM a WHERE id = $1", false, true),
            ("DELETE FROM a USING b", false, false),
            ("SELECT * FROM a", false, false),
        ] {
            let statement = Statement::of(Some(text));
            assert_eq!(
                (statement.expression, statement.change),
                (expression, change),
                "{text}"
            );
        }
        let merge = "MERGE INTO a USING b ON a.id = b.id WHEN MATCHED THEN DELETE";
        assert_eq!(Statement::of(Some(merge)).merges, [false, true]);
        let merge = "MERGE INTO a USING b ON a.id = b.id WHEN NOT MATCHED THEN INSERT VALUES (1)";
        assert_eq!(Statement::of(Some(merge)).merges, [true, false]);
    }

    #[test]
    fn the_functions_of_a_text_and_of_a_plan() {
        let text = "SELECT Pg_Notify ($1), a.\"Lo Get\"/* */(b), count(*) FROM t WHERE x IN ($2)";
        assert_eq!(
            Statement::of(Some(text)).functions,
            ["pg_notify", "Lo Get", "count", "in"]
        );
        let plan = "(pg_notify('c'::text, lower(name)) IS NULL) AND \"f\"(1)";
        assert_eq!(
            called(plan).collect::<Vec<_>>(),
            ["pg_notify", "lower", "f"]
        );
        assert_eq!(called("it's (a").count(), 0);
    }
}
