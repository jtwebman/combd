//! What a statement does to its connection, from its words alone. A wrong
//! guess is safe where it says too much: the statement gets a connection of
//! its own, or the server is asked once more.

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Kind {
    /// Its first word, in lower case.
    pub first: String,
    /// It may begin or end a transaction.
    pub control: bool,
    /// What it does lasts, on its connection: a lock, a temp table.
    pub keeps: bool,
    /// It changes a setting, for the statements after it.
    pub sets: bool,
    /// It puts everything back as the connection started.
    pub clears: bool,
    /// It can only read, as far as its first word says.
    pub reads: bool,
}

pub fn kind(sql: &str) -> Kind {
    let sql = code(sql);
    let mut words = sql.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).map(str::to_ascii_lowercase);
    let first = words.next().unwrap_or_default();
    let mut k = Kind {
        control: matches!(&first[..], "begin" | "start" | "commit" | "end" | "rollback" | "abort" | "savepoint" | "release" | "prepare"),
        keeps: matches!(&first[..], "prepare" | "execute" | "deallocate" | "declare" | "fetch" | "move" | "close" | "load"),
        reads: matches!(&first[..], "select" | "with" | "table" | "values"),
        ..Kind::default()
    };
    let mut before = first.clone();
    for (i, w) in words.enumerate() {
        if i == 0 {
            k.sets = matches!(&first[..], "set" | "reset" | "discard") && !matches!(&w[..], "local" | "transaction" | "constraints");
            k.clears = k.sets && first != "set" && w == "all";
        }
        k.keeps |= match &w[..] {
            "temp" | "temporary" => matches!(&before[..], "create" | "replace" | "into" | "local" | "global"),
            "pg_temp" | "currval" | "lastval" | "set_config" => true,
            w => w.contains("advisory_lock") || w.contains("advisory_unlock"),
        };
        before = w;
    }
    k.first = first;
    k
}

/// `sql` from its first word on: past spaces, comments, and brackets.
fn code(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(' || c == ';');
        if sql.starts_with("--") {
            sql = sql.split_once('\n').map_or("", |s| s.1);
        } else if sql.starts_with("/*") {
            let (mut deep, mut at) = (0, 0);
            let b = sql.as_bytes();
            while at < b.len() {
                match &b[at..(at + 2).min(b.len())] {
                    b"/*" => (deep, at) = (deep + 1, at + 2),
                    b"*/" => (deep, at) = (deep - 1, at + 2),
                    _ => at += 1,
                }
                if deep == 0 {
                    break;
                }
            }
            sql = &sql[at.min(sql.len())..];
        } else {
            return sql;
        }
    }
}

/// May it be more than one statement? (A `;` in its text also says so.)
pub fn many(sql: &str) -> bool {
    sql.trim_end_matches(|c: char| c.is_whitespace() || c == ';').contains(';')
}

/// The settings in a connection's `options`: `-c name=value`, with a `\`
/// before a space that's part of one.
pub fn options(s: &str) -> Option<Vec<(String, String)>> {
    let mut words = vec![String::new()];
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => words.last_mut()?.push(chars.next()?),
            c if c.is_whitespace() => words.push(String::new()),
            c => words.last_mut()?.push(c),
        }
    }
    let mut words = words.into_iter().filter(|w| !w.is_empty());
    let mut all = vec![];
    while let Some(w) = words.next() {
        let set = match &w[..] {
            "-c" => words.next()?,
            w => w.strip_prefix("--").or_else(|| w.strip_prefix("-c"))?.to_string(),
        };
        let (name, value) = set.split_once('=')?;
        all.push((name.to_string(), value.to_string()));
    }
    Some(all)
}

/// `s` in an SQL statement.
pub fn quoted(s: &str) -> String {
    // (An E'' string reads the same whatever the server's settings.)
    format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[test]
fn a_statements_words() {
    let k = |s: &str| {
        let k = kind(s);
        [(k.control, 'c'), (k.keeps, 'k'), (k.sets, 's'), (k.reads, 'r')].iter().filter(|x| x.0).map(|x| x.1).collect::<String>()
    };
    for (sql, want) in [
        ("SELECT 1", "r"),
        ("  -- a note; BEGIN\n /* and /* another */ */ (select 1)", "r"),
        ("/* never ends", ""),
        ("/*", ""),
        ("--", ""),
        ("", ""),
        ("begin", "c"),
        (";COMMIT AND CHAIN", "c"),
        ("PREPARE x AS SELECT 1", "ck"),
        ("INSERT INTO t VALUES (1)", ""),
        ("SET search_path = a", "s"),
        ("set session time zone 'UTC'", "s"),
        ("SET LOCAL search_path = a", ""),
        ("SET TRANSACTION READ ONLY", ""),
        ("RESET ALL", "s"),
        ("CREATE TEMP TABLE t (id int)", "k"),
        ("CREATE OR REPLACE TEMPORARY VIEW v AS SELECT 1", "k"),
        ("SELECT * INTO TEMP t FROM u", "kr"),
        ("SELECT temp FROM weather", "r"),
        ("SELECT pg_try_advisory_lock(1)", "kr"),
        ("SELECT pg_advisory_xact_lock(1)", "r"),
        ("SELECT currval('s')", "kr"),
        ("\u{e9}\u{e9} /* \u{e9} */", ""),
    ] {
        assert_eq!(k(sql), want, "{sql}");
    }
    assert!(kind("DISCARD ALL").clears && !kind("RESET work_mem").clears && !kind("SET \"all\" = 1").clears);
    assert_eq!(kind("Listen x").first, "listen");
    assert!(!many("SELECT 1; \n;") && many("SELECT 1; SELECT 2"));
    let own = |all: &[(&str, &str)]| Some(all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());
    assert_eq!(options("-c search_path=a,b -cgeqo=off --work_mem=1MB"), own(&[("search_path", "a,b"), ("geqo", "off"), ("work_mem", "1MB")]));
    assert_eq!(options(r"-c a=x\ y\\ "), own(&[("a", r"x y\")]));
    assert_eq!((options(""), options("-c"), options("-x 1"), options("-c a"), options("\\")), (own(&[]), None, None, None, None));
    assert_eq!(quoted(r"a'b\"), r"E'a\'b\\'");
}
