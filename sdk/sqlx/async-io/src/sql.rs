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
    /// It asks which id its connection made last, and makes none first.
    pub last: bool,
    /// It may make an id, from a sequence.
    pub makes: bool,
}

pub fn kind(sql: &str) -> Kind {
    let mut k = by_words(sql);
    // (The words may only be in some text.)
    if k.last {
        // Where that can't be told, it asks.
        let all = split(sql).unwrap_or_else(|| vec![(sql, sql.to_ascii_lowercase())]);
        let made = |(s, code): &(&str, String)| calls(code, "nextval") || !calls(code, "lastval") && !calls(code, "currval") && by_words(s).makes;
        k.last = all.iter().take_while(|s| !made(s)).any(|(_, code)| calls(code, "lastval") || calls(code, "currval"));
    }
    // (A script's first word doesn't speak for the rest.)
    k.makes |= many(sql);
    k
}

fn by_words(sql: &str) -> Kind {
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
        k.last |= matches!(&w[..], "currval" | "lastval");
        before = w;
    }
    k.makes = !(k.control || k.sets || k.reads && !sql.contains('('));
    k.first = first;
    k
}

/// Does `code` (as `split` has it) call this function?
fn calls(code: &str, name: &str) -> bool {
    code.split(name).skip(1).any(|after| after.trim_start().starts_with('('))
}

/// `sql` from its first word on: past spaces, comments, and brackets.
fn code(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(' || c == ';');
        if sql.starts_with("--") {
            sql = sql.split_once('\n').map_or("", |s| s.1);
        } else if sql.starts_with("/*") {
            sql = &sql[comment(sql.as_bytes()).unwrap_or(sql.len())..];
        } else {
            return sql;
        }
    }
}

/// How long the comment is that `b` starts with. `None`: it never ends.
fn comment(b: &[u8]) -> Option<usize> {
    let (mut deep, mut at) = (0, 0);
    loop {
        match b.get(at..at + 2)? {
            b"/*" => (deep, at) = (deep + 1, at + 2),
            b"*/" => (deep, at) = (deep - 1, at + 2),
            _ => at += 1,
        }
        if deep == 0 {
            return Some(at);
        }
    }
}

/// A script's statements, each with its code alone: in lower case, and with
/// spaces for its text, quoted names, and comments. `None`: it can't be told
/// where one of those ends.
fn split(sql: &str) -> Option<Vec<(&str, String)>> {
    let b = sql.as_bytes();
    let mut code = b.to_ascii_lowercase();
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
    let (mut all, mut from, mut at) = (vec![], 0, 0);
    while at < b.len() {
        let rest = &b[at..];
        let after = |n: usize| at >= n && word(b[at - n]);
        let n = match b[at] {
            b'-' if rest.starts_with(b"--") => rest.iter().position(|c| matches!(c, b'\n' | b'\r')).unwrap_or(rest.len()),
            b'/' if rest.starts_with(b"/*") => comment(rest)?,
            // (Two in a row in it are two texts here, which is the same.)
            b'"' => rest[1..].iter().position(|&c| c == b'"')? + 2,
            b'\'' => {
                let escapes = after(1) && code[at - 1] == b'e' && !after(2);
                let mut n = 1;
                while *rest.get(n)? != b'\'' {
                    n += if escapes && rest[n] == b'\\' { 2 } else { 1 };
                }
                // Does it end here? That depends on the server's settings.
                if !escapes && rest[n - 1] == b'\\' {
                    return None;
                }
                n + 1
            }
            b'$' if !after(1) => match rest[1..].iter().position(|&c| !word(c)) {
                Some(n) if rest[n + 1] == b'$' && !rest[1].is_ascii_digit() => {
                    let tag = &rest[..n + 2];
                    rest[tag.len()..].windows(tag.len()).position(|w| w == tag)? + 2 * tag.len()
                }
                _ => 1,
            },
            b';' => {
                all.push((from, at));
                from = at + 1;
                1
            }
            _ => 1,
        };
        if n > 1 {
            code[at..at + n].fill(b' ');
        }
        at += n;
    }
    all.push((from, b.len()));
    let code = String::from_utf8(code).ok()?;
    Some(all.into_iter().map(|(a, z)| (&sql[a..z], code[a..z].to_string())).filter(|(_, code)| !code.trim().is_empty()).collect())
}

/// What a script that worked leaves set, a statement for each. `None`: that
/// can't be told.
pub fn settings(sql: &str) -> Option<Vec<String>> {
    let all: Vec<_> = split(sql)?.into_iter().map(|(s, _)| (s, by_words(s))).collect();
    let undone = all.iter().any(|(_, k)| matches!(&k.first[..], "rollback" | "abort" | "savepoint"));
    let sets: Vec<_> = all.into_iter().filter(|(_, k)| k.sets).map(|(s, _)| s.trim().to_string()).collect();
    (sets.is_empty() || !undone).then_some(sets)
}

/// Which setting a `SET` or `RESET` is for. Where that isn't plain, it's all
/// of the statement.
pub fn setting(sql: &str) -> String {
    let words: Vec<String> = code(sql).split(|c: char| c.is_whitespace() || c == '=' || c == ';').filter(|w| !w.is_empty()).skip(1).take(3).map(|w| w.replace('"', "").to_ascii_lowercase()).collect();
    let words: Vec<&str> = words.iter().map(|w| &w[..]).collect();
    let name = match &words[..] {
        ["session", "characteristics", ..] => sql,
        ["session", "authorization", ..] => "session_authorization",
        ["time", "zone", ..] | ["session", "time", "zone"] => "timezone",
        ["session", name, ..] | [name, ..] => match *name {
            "names" => "client_encoding",
            "schema" => "search_path",
            name => name,
        },
        [] => sql,
    };
    let plain = name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.') && !code(sql).to_ascii_lowercase().starts_with("discard");
    if plain { name } else { sql }.to_string()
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
        [(k.control, 'c'), (k.keeps, 'k'), (k.sets, 's'), (k.reads, 'r'), (k.last, 'l')].iter().filter(|x| x.0).map(|x| x.1).collect::<String>()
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
        ("SELECT currval('s')", "krl"),
        ("INSERT INTO t VALUES (lastval ())", "kl"),
        ("SELECT nextval('s') = currval('s')", "kr"),
        ("INSERT INTO t VALUES (1); SELECT lastval()", "k"),
        ("SET a = 1; SELECT * FROM t; SELECT lastval()", "ksl"),
        ("INSERT INTO t VALUES ('lastval()', $$ currval( $$) -- lastval()", "k"),
        ("SELECT 'a\\', lastval()", "krl"),
        ("SELECT lastval FROM t", "kr"),
        ("\u{e9}\u{e9} /* \u{e9} */", ""),
    ] {
        assert_eq!(k(sql), want, "{sql}");
    }
    assert!(kind("DISCARD ALL").clears && !kind("RESET work_mem").clears && !kind("SET \"all\" = 1").clears);
    assert_eq!(kind("Listen x").first, "listen");
    let makes = |s: &str| kind(s).makes;
    assert!(makes("INSERT INTO t VALUES (1)") && makes("SELECT make()") && makes("BEGIN; INSERT INTO t VALUES (1)") && !makes("BEGIN") && !makes("SET a = 1") && !makes("SELECT id FROM t"));
    assert!(!many("SELECT 1; \n;") && many("SELECT 1; SELECT 2"));
    let own = |all: &[(&str, &str)]| Some(all.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());
    assert_eq!(options("-c search_path=a,b -cgeqo=off --work_mem=1MB"), own(&[("search_path", "a,b"), ("geqo", "off"), ("work_mem", "1MB")]));
    assert_eq!(options(r"-c a=x\ y\\ "), own(&[("a", r"x y\")]));
    assert_eq!((options(""), options("-c"), options("-x 1"), options("-c a"), options("\\")), (own(&[]), None, None, None, None));
    assert_eq!(quoted(r"a'b\"), r"E'a\'b\\'");
}

#[test]
fn a_scripts_statements() {
    let all = |s: &'static str| split(s).map(|all| all.into_iter().map(|(s, _)| s.trim()).collect::<Vec<_>>());
    for (sql, want) in [
        ("", &[][..]),
        (" ;; -- none; of\n/* these; */", &[]),
        ("a; b;", &["a", "b"]),
        ("a 'x;''y;' b; c", &["a 'x;''y;' b", "c"]),
        ("a \"x;y\"; c", &["a \"x;y\"", "c"]),
        ("a E'x\\';y'; c", &["a E'x\\';y'", "c"]),
        ("a 'C:\\x;y'; c", &["a 'C:\\x;y'", "c"]),
        ("a $$x;'$$; b $a$;$$;$a$; c", &["a $$x;'$$", "b $a$;$$;$a$", "c"]),
        ("a $1; b$x$; c $2", &["a $1", "b$x$", "c $2"]),
        ("a -- it's; b\n; c /* it's; /* ; */ */; d", &["a -- it's; b", "c /* it's; /* ; */ */", "d"]),
        ("\u{e9} '\u{e9};' \u{e9}; b", &["\u{e9} '\u{e9};' \u{e9}", "b"]),
    ] {
        assert_eq!(all(sql).as_deref(), Some(want), "{sql}");
    }
    // (Whether a `\` hides the quote after it is the server's to say.)
    for sql in ["a 'x", "a \"x", "a $$x", "a /* x", "a 'x\\'; b", "a E'x\\'", "a E'\\"] {
        assert_eq!(all(sql), None, "{sql}");
    }
}

#[test]
fn what_a_script_leaves_set() {
    let own = |all: &[&str]| Some(all.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(settings("SET a = 1; CREATE TABLE t (x text DEFAULT '; SET b = 2'); SET LOCAL c = 3;\n-- d\nRESET d; UPDATE t SET x = 1"), own(&["SET a = 1", "-- d\nRESET d"]));
    assert_eq!(settings("BEGIN; SET a = 1; COMMIT"), own(&["SET a = 1"]));
    assert_eq!(settings("BEGIN; INSERT INTO t VALUES (1); ROLLBACK"), own(&[]));
    assert_eq!((settings("BEGIN; SET a = 1; ROLLBACK"), settings("SET a = 'b\\'; SET b = 1")), (None, None));
    for (sql, want) in [
        ("SET search_path = a, b", "search_path"),
        ("set session Search_Path to a", "search_path"),
        ("SET SCHEMA 'a'", "search_path"),
        ("/* a */ SET work_mem='1MB';", "work_mem"),
        ("SET \"TimeZone\" = 'UTC'", "timezone"),
        ("SET TIME ZONE 'UTC'", "timezone"),
        ("SET SESSION TIME ZONE LOCAL", "timezone"),
        ("RESET TIME ZONE", "timezone"),
        ("SET NAMES 'UTF8'", "client_encoding"),
        ("RESET app.user", "app.user"),
        ("SET SESSION AUTHORIZATION a", "session_authorization"),
        ("SET SESSION ROLE a", "role"),
        ("RESET ALL", "all"),
        ("DISCARD PLANS", "DISCARD PLANS"),
        ("SET /* a */ b = 1", "SET /* a */ b = 1"),
        ("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY", "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"),
    ] {
        assert_eq!(setting(sql), want);
    }
}
