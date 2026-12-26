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

/// `combd build [dir]`: its crate, for wasm32 (`target`), into `modules/<package>.wasm`
/// (where `module = "<package>"` in combd.toml finds it).
pub fn build(dir: &Path) -> Result<(), String> {
    let cargo = std::fs::read_to_string(dir.join("Cargo.toml")).map_err(|e| format!("{}: {e}", dir.join("Cargo.toml").display()))?;
    let pkg: toml::Table = toml::from_str(&cargo).map_err(|e| format!("Cargo.toml: {e}"))?;
    let name = pkg.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).ok_or("Cargo.toml: no package name")?.to_string();
    let said = target(&pkg)?;
    let target = said.unwrap_or(OLD);
    if missing(dir, target) {
        return Err(format!("this Rust can't build for {target} yet. Add it, once:\n  rustup target add {target}"));
    }
    let status = std::process::Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["build", "--release", "--target", target])
        // A `main.rs` beside it is for this machine, and its .wasm would have
        // the same name.
        .args(pkg.contains_key("lib").then_some("--lib"))
        .current_dir(dir)
        .status()
        .map_err(|e| format!("cargo: {e} (combd builds Rust apps with cargo: https://rustup.rs)"))?;
    if !status.success() {
        return Err("cargo build failed".into());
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
