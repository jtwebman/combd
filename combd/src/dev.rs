//! `combd new`, `combd build`, `combd dev`: an app from nothing to running
//! here, the way the quickstart (`docs/src/quickstart.md`) goes.

use std::path::Path;

/// An app's name: it names its package, its module, and its folder.
fn ident(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

const MANIFEST: &str = r#"# A combd app: its processes, and the routes that reach them.
[app]
name = "NAME"
# Locally, browsers (and curl) send NAME.localhost to 127.0.0.1.
domains = ["NAME.localhost"]

# A stateless process: the page.
[http.web]
module = "NAME"
routes = ["/"]

# A durable object per id: a counter, with its own SQLite database.
[durable.counter]
module = "NAME"
routes = ["/counter/:id/*"]
"#;

const CARGO: &str = r#"[package]
name = "NAME"
version = "0.1.0"
edition = "2021"
publish = false

# Its own workspace: it builds for wasm32 on its own.
[workspace]

[lib]
crate-type = ["cdylib"]

[dependencies]
combd-sdk = { git = "https://github.com/jtwebman/combd" }

[profile.release]
opt-level = "s"
lto = true
panic = "abort"
strip = true

# What `combd build` builds for: the one where Rust's clocks and println! work.
[package.metadata.combd]
target = "wasm32-wasip1"
"#;

/// What an app is built for unless its Cargo.toml says (`target`). Apps made
/// before 0.2.1 say nothing, and build as they did.
const OLD: &str = "wasm32-unknown-unknown";
const NEW: &str = "wasm32-wasip1";

/// What this crate says to build for: `[package.metadata.combd] target`.
fn target(cargo: &toml::Table) -> Result<Option<&str>, String> {
    let Some(t) = cargo["package"].get("metadata").and_then(|m| m.get("combd")).and_then(|c| c.get("target")) else { return Ok(None) };
    match t.as_str() {
        Some(t) if t == OLD || t == NEW => Ok(Some(t)),
        _ => Err(format!("Cargo.toml: package.metadata.combd.target is {t}: want {NEW:?} or {OLD:?}")),
    }
}

/// `target` isn't there for the Rust that builds `dir`. (`false`, too, if
/// rustc can't say: then cargo does.)
fn missing(dir: &Path, target: &str) -> bool {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
    let out = std::process::Command::new(rustc).args(["--print", "target-libdir", "--target", target]).current_dir(dir).output();
    out.is_ok_and(|o| o.status.success() && !Path::new(String::from_utf8_lossy(&o.stdout).trim()).exists())
}

const LIB: &str = r##"//! NAME: a page (`web`, stateless) and a counter (`counter`, a durable
//! object: one per id, each with its own SQLite). See combd.toml.

use combd_sdk::{cell, json, sql, Request, Response};

const PAGE: &str = r#"<!doctype html>
<title>NAME</title>
<h1>NAME</h1>
<p>Clicked <b id="n">?</b> times. <button id="b">Click</button></p>
<script>
const show = r => r.json().then(v => n.textContent = v.count);
fetch("/counter/demo/").then(show);
b.onclick = () => fetch("/counter/demo/incr", { method: "POST" }).then(show);
</script>
"#;

fn handle(req: Request) -> Response {
    match (req.kind, req.method, req.route()) {
        ("api", "GET", "/") => Response::html(PAGE),
        ("do", "POST", "/incr") => {
            sql::run("CREATE TABLE IF NOT EXISTS counter (n INTEGER NOT NULL)", &[]).unwrap();
            sql::run("INSERT INTO counter (rowid, n) VALUES (1, 1) ON CONFLICT (rowid) DO UPDATE SET n = n + 1", &[]).unwrap();
            count()
        }
        ("do", "GET", "" | "/") => count(),
        _ => Response::text(404, "not found\n"),
    }
}

fn count() -> Response {
    let n = sql::run("SELECT n FROM counter", &[]).ok().and_then(|rows| rows.first()?.first().cloned()).unwrap_or(json!(0));
    Response::json(200, &json!({ "count": n }))
}

cell!(handle);
"##;

/// `combd new <name>`: a folder (in `parent`) with an app that runs.
pub fn new(parent: &Path, name: &str) -> Result<(), String> {
    if !ident(name) {
        return Err(format!("{name:?}: an app's name is lowercase letters, digits, - and _"));
    }
    let dir = parent.join(name);
    if dir.exists() {
        return Err(format!("{name} is already there"));
    }
    let files = [
        ("combd.toml", MANIFEST.replace("NAME", name)),
        ("Cargo.toml", CARGO.replace("NAME", name)),
        ("src/lib.rs", LIB.replace("NAME", name)),
        (".gitignore", "/target\n/modules\n/data\n".into()),
    ];
    for (path, text) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| format!("{}: {e}", p.display()))?;
        std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    println!("made {name}/. Next:\n  cd {name}\n  combd dev\nthen open http://{name}.localhost:8080");
    Ok(())
}

/// Why a build of code that was written for a server failed, where cargo's own
/// error doesn't name the cause. `tree`: what the app has under it for the
/// cell's target, a line for each, `name v1.2.3 (from)|its,features`, with no
/// `(from)` for crates.io's. `lock`: its Cargo.lock, which has the lines of
/// `[patch.crates-io]` that came to nothing.
fn cause(tree: &str, lock: &toml::Table) -> Option<String> {
    let docs = "https://docs.combd.dev";
    let all: Vec<(&str, &str, bool, Vec<&str>)> = tree
        .lines()
        .filter_map(|l| {
            let (p, f) = l.split_once('|')?;
            let mut w = p.split(' ');
            let (name, v) = (w.next()?, w.next()?.strip_prefix('v')?);
            Some((name, v, w.next().is_none(), f.trim_end_matches(" (*)").split(',').collect()))
        })
        .collect();
    // The part of a version that cargo keeps the same.
    let line = |v: &str| v.split('.').take(if v.starts_with("0.") { 2 } else { 1 }).collect::<Vec<_>>().join(".");
    let unused = lock.get("patch").and_then(|p| p.get("unused")).and_then(|u| u.as_array()).into_iter().flatten().filter_map(|u| Some((u["name"].as_str()?, u["version"].as_str()?)));
    let old: std::collections::BTreeSet<(&str, &str)> = unused.filter(|(n, v)| all.iter().any(|(name, has, theirs, _)| *theirs && *name == *n && line(has) == line(v))).collect();
    if !old.is_empty() {
        // (Without its number, cargo may stop at crates.io's newest.)
        let names = old.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(" and ");
        let run: String = old.iter().map(|(n, v)| format!("\n  cargo update {n} --precise {v}")).collect();
        return Some(format!("Cargo.lock holds on to crates.io's {names}, so the lines under [patch.crates-io] do nothing. Run this once:{run}"));
    }
    let sockets = ["fs", "io-std", "net", "process", "rt-multi-thread", "signal"];
    if all.iter().any(|(n, _, theirs, f)| *n == "tokio" && *theirs && f.iter().any(|f| sockets.contains(f))) {
        return Some(format!("the real tokio doesn't build for a cell. Add combd's to Cargo.toml ({docs}/axum.html):\n  [patch.crates-io]\n  tokio = {{ git = \"https://github.com/jtwebman/combd\" }}\nand if there's a Cargo.lock, run: cargo update tokio --precise 1.999.0"));
    }
    if all.iter().any(|(n, _, _, f)| *n == "sqlx-core" && f.iter().any(|f| f.starts_with("_rt-tokio") || (f.starts_with("_tls-") && *f != "_tls-none"))) {
        return Some(format!("sqlx's runtime-tokio and tls features don't build for a cell. There it wants runtime-async-std, and your own machine can keep what it has: {docs}/sqlx.html#your-tests"));
    }
    None
}

/// Ask cargo what `cause` needs, once a build failed. (Not before: one that
/// works by a way of its own is never refused.)
fn trouble(dir: &Path, target: &str) -> Option<String> {
    let out = cargo(dir).args(["tree", "-q", "-e", "normal", "--target", target, "--prefix", "none", "-f", "{p}|{f}"]).output().ok().filter(|o| o.status.success())?;
    // (In a workspace, the lock is further up.)
    let lock = dir.canonicalize().ok()?.ancestors().find_map(|d| std::fs::read_to_string(d.join("Cargo.lock")).ok()).unwrap_or_default();
    cause(&String::from_utf8_lossy(&out.stdout), &toml::from_str(&lock).unwrap_or_default())
}

fn cargo(dir: &Path) -> std::process::Command {
    let mut c = std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.current_dir(dir);
    c
}

/// `combd build [dir]`: its crate, for wasm32 (`target`), into `modules/<package>.wasm`
/// (where `module = "<package>"` in combd.toml finds it).
pub fn build(dir: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| format!("{}: {e}", dir.join("Cargo.toml").display()))?;
    let pkg: toml::Table = toml::from_str(&text).map_err(|e| format!("Cargo.toml: {e}"))?;
    let name = pkg.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).ok_or("Cargo.toml: no package name")?.to_string();
    let said = target(&pkg)?;
    let target = said.unwrap_or(OLD);
    if missing(dir, target) {
        return Err(format!("this Rust can't build for {target} yet. Add it, once:\n  rustup target add {target}"));
    }
    let status = cargo(dir)
        .args(["build", "--release", "--target", target])
        // A `main.rs` beside it is for this machine, and its .wasm would have
        // the same name.
        .args(pkg.contains_key("lib").then_some("--lib"))
        .status()
        .map_err(|e| format!("cargo: {e} (combd builds Rust apps with cargo: https://rustup.rs)"))?;
    if !status.success() {
        return Err(trouble(dir, target).map_or("cargo build failed".into(), |why| format!("cargo build failed: {why}")));
    }
    let wasm = dir.join(format!("target/{target}/release/{}.wasm", name.replace('-', "_")));
    std::fs::create_dir_all(dir.join("modules")).map_err(|e| e.to_string())?;
    let to = dir.join(format!("modules/{name}.wasm"));
    std::fs::copy(&wasm, &to).map_err(|e| format!("{}: {e}", wasm.display()))?;
    println!("built {}", to.display());
    if said.is_none() {
        println!("for {OLD}, where Rust's clocks panic and println! goes nowhere. For {NEW}, where they work, add to Cargo.toml:\n  [package.metadata.combd]\n  target = \"{NEW}\"");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// The errors of code that comes from a server.
    /// The lines are cargo's own.
    #[test]
    fn a_build_that_failed_says_what_to_do() {
        let lock = |unused: &str| toml::from_str(&format!("version = 4\n[[package]]\nname = \"tokio\"\nversion = \"1.48.0\"\n{unused}")).unwrap();
        let say = |tree: &str, unused: &str| super::cause(tree, &lock(unused)).unwrap_or_default();
        let real = "app v0.1.0 (/a b/app)|\ntokio v1.48.0|bytes,fs,full,net\nreqwest v0.12.28| (*)\n";
        let unused = "[[patch.unused]]\nname = \"tokio\"\nversion = \"1.999.0\"\n[[patch.unused]]\nname = \"reqwest\"\nversion = \"0.12.999\"\n[[patch.unused]]\nname = \"home\"\nversion = \"0.5.999\"\n";
        assert!(say(real, unused).ends_with("\n  cargo update reqwest --precise 0.12.999\n  cargo update tokio --precise 1.999.0"), "{}", say(real, unused));
        // Another line of versions: an update wouldn't help.
        assert_eq!(say("reqwest v0.11.4|json\nhome v0.6.0|", unused), "");
        assert!(say(real, "").contains("[patch.crates-io]\n  tokio = "));
        let ours = "tokio v1.999.0 (https://github.com/jtwebman/combd#5fb19a83)|fs,full,net\ntokio v1.55.0 (https://github.com/tokio-rs/tokio?tag=tokio-1.55.0#5fb19a83)|sync\ntokio v1.55.0|rt,sync";
        assert_eq!(say(ours, ""), "");
        for (f, bad) in [("_rt-tokio,crc", true), ("_rt-async-std,_tls-rustls (*)", true), ("_rt-async-std,_tls-none,any (*)", false)] {
            assert_eq!(say(&format!("sqlx-core v0.8.6|{f}"), "").contains("runtime-async-std"), bad, "{f}");
        }
    }

    /// `combd new` makes an app whose manifest reads, and whose source is
    /// the template with its name in (the raw strings intact).
    #[test]
    fn a_new_app_is_whole() {
        let dir = crate::store::tempdir::Dir::new();
        super::new(&dir.0, "hello-app").unwrap();
        let app = dir.0.join("hello-app");
        let lib = std::fs::read_to_string(app.join("src/lib.rs")).unwrap();
        assert!(lib.contains("<title>hello-app</title>") && lib.contains("const PAGE: &str = r#\"<!doctype html>") && lib.contains("</script>\n\"#;"), "{lib}");
        // Its module where `combd build` puts it.
        std::fs::create_dir(app.join("modules")).unwrap();
        std::fs::write(app.join("modules/hello-app.wasm"), b"").unwrap();
        let m = crate::manifest::load(&app).unwrap().unwrap();
        assert!(m.processes.contains_key("web") && m.processes.contains_key("counter"));
        // It's built for wasm32-wasip1; one that says nothing, as before.
        let cargo = std::fs::read_to_string(app.join("Cargo.toml")).unwrap();
        let read = |c: &str| super::target(&toml::from_str(c).unwrap()).map(|t| t.map(String::from));
        assert_eq!(read(&cargo), Ok(Some("wasm32-wasip1".into())));
        assert_eq!(read(cargo.split("# What `combd").next().unwrap()), Ok(None));
        assert!(read("[package]\nname = \"a\"\n[package.metadata.combd]\ntarget = \"wasm64\"").unwrap_err().contains("wasm64"));
        assert!(super::new(&dir.0, "Bad Name").is_err());
        assert!(super::new(&dir.0, "hello-app").is_err(), "already there");
    }
}
