//! An app's manifest: `combd.toml`, `combd.yaml`, or `combd.json` (exactly
//! one), shipped with its code. All three read into the same tree and get the
//! same checks, and every mistake is reported at once. Any mistake and
//! nothing starts.
//!
//! ```toml
//! [app]
//! name = "shop"
//!
//! [vars]
//! LOG_LEVEL = "info"                          # a default; its type is string
//! PG_MAX = { type = "int", min = 1, default = 8 }
//! REGION = { type = "string" }                # no default: every env sets it
//! "MY_FLAG?" = { type = "bool" }              # ? = optional
//!
//! [secrets]
//! PG_MAIN_URL = { secret = "pg-url", type = "url" }   # env var -> secret name
//! "SIGNING_KEY?" = "jwt-key"                          # secrets never have defaults
//!
//! # A process's type is its table: http, ws, durable, or pool.
//! [http.api]
//! module = "shop"                             # modules/shop.wasm
//! routes = ["shop.example.com/api/*"]
//!
//! [durable.cart]
//! module = "shop"
//! routes = ["/cart/:id/*"]
//!
//! [pool.main]                                 # code names it: {"db": "main"}
//! module = "combd:postgres"
//! url = "$PG_MAIN_URL"
//! connection.timeout_ms = 3000
//! max = "$PG_MAX"
//! callers = ["api", "cart"]
//!
//! [env.staging]                               # deployed as shop@staging
//! domains = ["staging.shop.example.com"]
//! vars = { LOG_LEVEL = "debug", PG_MAX = 2, REGION = "us" }
//! ```
//!
//! An environment (`[env.<name>]`) is an app of its own to the rest of
//! combd, named `<app>@<name>`: so its objects, vars, secrets, pools,
//! versions, and tokens' scopes are apart because any two apps' are.
//!
//! Types: `string` (with an optional `pattern`), `int` (i64), `float` (f64),
//! `bool`, `datetime` (RFC 3339, offset required), `url`, and `enum`. `int`
//! and `float` take `min` and `max`. A process kind lists its settings the
//! same way. A `$NAME` setting must be exactly the type the setting wants:
//! no conversions. `$$` is a literal `$`.

use serde_json::{Map, Value as Json};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub enum Ty {
    Str,
    Int,
    Float,
    Bool,
    Datetime,
    Url,
    /// One or more, in PEM: a private CA's.
    Cert,
    /// Of text: a setting's only.
    List,
    Enum(Vec<String>),
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub ty: Ty,
    pub default: Option<Json>,
    pub optional: bool,
    /// For int and float: the value. For string: its length in characters.
    /// For datetime: a datetime.
    min: Option<Json>,
    max: Option<Json>,
    pattern: Option<regex::Regex>,
    /// Secrets: the name in the secret store.
    pub secret: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Var,
    Secret,
    Setting,
}

#[derive(Debug)]
pub struct Manifest {
    /// `shop`, or for an environment `shop@staging`.
    pub app: String,
    /// The hosts its routes answer on. With more than one app on a node,
    /// every app names its own, and no two share one.
    pub domains: Vec<String>,
    pub vars: BTreeMap<String, Spec>,
    pub secrets: BTreeMap<String, Spec>,
    pub processes: BTreeMap<String, Process>,
    pub pools: BTreeMap<String, Pool>,
    /// `[modules.<name>] engine`: how each module runs (a module not listed
    /// runs interpreted, for now: compiled needs builders).
    pub modules: BTreeMap<String, crate::engine::Kind>,
}

/// A process: its kind, its settings (by dotted key), and who may reach it.
#[derive(Debug, PartialEq, Clone)]
pub struct Process {
    /// `combd:...` for a built-in kind (a pool's, or one of `builtin::KINDS`),
    /// else the app's module `modules/<kind>.wasm`.
    pub kind: String,
    pub settings: BTreeMap<String, Json>,
    /// Who may reach it from the internet.
    pub routes: Vec<Route>,
    /// Which processes may `call` or `send` to it.
    pub callers: Vec<String>,
    /// The hosts it may reach over HTTP (`fetch`): none, unless it says.
    pub fetch: Vec<crate::fetch::Rule>,
    /// The CA of each entry there that has one: the certificates (in PEM), or
    /// until it's resolved, maybe the var or secret they're in.
    pub fetch_ca: Vec<(crate::fetch::Rule, Json)>,
    /// When it's run on its own (`cron`, `cron.rs`): `minute hour day month
    /// weekday`, in UTC. Each is checked, and there once.
    pub cron: Vec<String>,
    /// A topic's (`topic.rs`), as it reads them.
    pub subscribers: Vec<String>,
}

impl Process {
    /// Its table: `http`, `ws`, `durable`, or `pool` (a pool's connection).
    pub fn ty(&self) -> &'static str {
        let on = |k: &str| self.settings.get(k) == Some(&Json::Bool(true));
        if on("durable") {
            "durable"
        } else if self.kind.starts_with("combd:") {
            "pool"
        } else if on("socket") {
            "ws"
        } else {
            "http"
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub struct Pool {
    pub settings: BTreeMap<String, Json>,
    /// Which processes may hold a lease.
    pub owners: Vec<String>,
}

/// `host/path` or `/path` (any host). A `:name` segment captures it, and a
/// final `*` takes the rest.
#[derive(Debug, PartialEq, Clone)]
pub struct Route {
    pub text: String,
    pub host: Option<String>,
    pub segs: Vec<Seg>,
}

#[derive(Debug, PartialEq, Clone)]
pub enum Seg {
    Lit(String),
    Param(String),
    Rest,
}

/// One environment's values: vars by env var name, secrets by secret name.
#[derive(Default)]
pub struct EnvValues {
    pub vars: BTreeMap<String, Json>,
    pub secrets: BTreeMap<String, String>,
}

/// Everything resolved for one environment, checked, defaults filled in.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    /// What processes see as env vars.
    pub environ: Vec<(String, String)>,
    pub processes: BTreeMap<String, Process>,
    pub pools: BTreeMap<String, Pool>,
    pub modules: BTreeMap<String, crate::engine::Kind>,
}

/// The settings each built-in kind takes, in the same spec format.
fn schema(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "combd:postgres" => {
            r#"
            url = { type = "url" }
            "ca?" = { type = "certificate" }
            "connection.timeout_ms" = { type = "int", min = 1, max = 600000, default = 5000 }
            "connection.retries" = { type = "int", min = 0, max = 10, default = 3 }
            statement_timeout_ms = { type = "int", min = 1, max = 3600000, default = 5000 }
            "#
        }
        "combd:redis" => {
            r#"
            url = { type = "url" }
            "ca?" = { type = "certificate" }
            "connection.timeout_ms" = { type = "int", min = 1, max = 600000, default = 5000 }
            "connection.retries" = { type = "int", min = 0, max = 10, default = 3 }
            timeout_ms = { type = "int", min = 1, max = 3600000, default = 5000 }
            "#
        }
        // What each type takes, of the app's own processes.
        "combd:http" => {
            r#"
            timeout_ms = { type = "int", min = 1, max = 900000, default = 30000 }
            max_concurrent = { type = "int", min = 1, max = 1000, default = 32 }
            fresh = { type = "bool", default = false }
            cpu = { type = "bool", default = false }
            "queue?" = { type = "int", min = 1, max = 10000 }
            "stream_mb?" = { type = "int", min = 1, max = 5120 }
            "body_kb?" = { type = "int", min = 1, max = 65536 }
            "memory_kb?" = { type = "int", min = 64, max = 4194304 }
            "#
        }
        "combd:ws" => {
            r#"
            timeout_ms = { type = "int", min = 1, max = 900000, default = 30000 }
            mailbox = { type = "int", min = 1, max = 1000000, default = 1000 }
            hibernate_ms = { type = "int", min = 0, max = 86400000, default = 5000 }
            hibernate = { type = "enum", values = ["auto", "app", "off"], default = "auto" }
            on_close = { type = "enum", values = ["wake", "drop"], default = "wake" }
            state_kb = { type = "int", min = 1, max = 1024, default = 4 }
            "memory_kb?" = { type = "int", min = 64, max = 4194304 }
            "#
        }
        "combd:durable" => {
            r#"
            timeout_ms = { type = "int", min = 1, max = 900000, default = 30000 }
            mailbox = { type = "int", min = 1, max = 1000000, default = 1000 }
            batch = { type = "int", min = 1, max = 10000, default = 100 }
            placement = { type = "enum", values = ["nearest", "first", "spread", "pin"], default = "nearest" }
            "pin?" = { type = "string", pattern = "^[a-z0-9-]+(,[a-z0-9-]+)*$" }
            fallback = { type = "enum", values = ["nearest", "none"], default = "nearest" }
            scope = { type = "enum", values = ["zone", "region", "fleet"], default = "region" }
            max_concurrent = { type = "int", min = 1, max = 1000, default = 1 }
            "body_kb?" = { type = "int", min = 1, max = 65536 }
            "memory_kb?" = { type = "int", min = 64, max = 4194304 }
            "#
        }
        // All of them, with how it runs: what the host reads.
        "combd:user" => {
            r#"
            timeout_ms = { type = "int", min = 1, max = 900000, default = 30000 }
            mailbox = { type = "int", min = 1, max = 1000000, default = 1000 }
            batch = { type = "int", min = 1, max = 10000, default = 100 }
            placement = { type = "enum", values = ["nearest", "first", "spread", "pin"], default = "nearest" }
            "pin?" = { type = "string", pattern = "^[a-z0-9-]+(,[a-z0-9-]+)*$" }
            fallback = { type = "enum", values = ["nearest", "none"], default = "nearest" }
            scope = { type = "enum", values = ["zone", "region", "fleet"], default = "region" }
            max_concurrent = { type = "int", min = 1, max = 1000, default = 32 }
            fresh = { type = "bool", default = false }
            cpu = { type = "bool", default = false }
            "queue?" = { type = "int", min = 1, max = 10000 }
            "stream_mb?" = { type = "int", min = 1, max = 5120 }
            "body_kb?" = { type = "int", min = 1, max = 65536 }
            durable = { type = "bool", default = false }
            socket = { type = "bool", default = false }
            hibernate_ms = { type = "int", min = 0, max = 86400000, default = 5000 }
            hibernate = { type = "enum", values = ["auto", "app", "off"], default = "auto" }
            on_close = { type = "enum", values = ["wake", "drop"], default = "wake" }
            state_kb = { type = "int", min = 1, max = 1024, default = 4 }
            "memory_kb?" = { type = "int", min = 64, max = 4194304 }
            "#
        }
        "combd:pool" => {
            r#"
            member = { type = "string" }
            max = { type = "int", min = 1, max = 10000, default = 8 }
            wait_ms = { type = "int", min = 1, max = 600000, default = 5000 }
            lease_ms = { type = "int", min = 1, max = 86400000, default = 60000 }
            idle_ms = { type = "int", min = 0, max = 86400000, default = 60000 }
            session_idle_ms = { type = "int", min = 1, max = 86400000, default = 60000 }
            on_manager_loss = { type = "enum", values = ["finish", "stop"], default = "finish" }
            "#
        }
        _ => return None,
    })
}

/// A process's type is its table: `[http.web]`, `[ws.viewer]`, ...
const TYPES: [&str; 4] = ["http", "ws", "durable", "pool"];

/// Kinds a pool can hand out.
const POOLABLE: [&str; 2] = ["combd:postgres", "combd:redis"];

fn settings_of(kind: &str) -> BTreeMap<String, Spec> {
    let read = |text: &str| -> BTreeMap<String, Spec> {
        let t: Json = toml::from_str(text).unwrap();
        t.as_object().unwrap().iter().map(|(k, v)| spec(Side::Setting, k, v).unwrap()).collect()
    };
    // An object combd ships: a durable object's, but for those about a
    // module of the app's or requests from the internet, and its own.
    if let Some(k) = crate::builtin::find(kind) {
        let mut all = settings_of("combd:durable");
        all.retain(|s, _| !["batch", "body_kb", "memory_kb", "max_concurrent"].contains(&s.as_str()));
        all.extend(read(k.settings));
        return all;
    }
    read(schema(kind).unwrap())
}

const FORMATS: [&str; 3] = ["toml", "yaml", "json"];

/// Hard caps; a spec's own `max` can only go lower. One value fits a PEM
/// certificate chain (Cloudflare allows 5 KB a var, Heroku 32 KB in all).
const MAX_VALUE: usize = 16 * 1024;
const MAX_ENVIRON: usize = 256 * 1024;
const MAX_NAMES: usize = 512;
const MAX_FILE: u64 = 1 << 20;
const MAX_PATTERN: usize = 1024;
/// What a list may have.
const MAX_LIST: usize = 100;
/// Schedules of one process.
const MAX_CRON: usize = 20;

/// The one file named `stem.{toml,yaml,json}` in `dir`, read into a tree.
fn read_one(dir: &Path, stem: &str) -> Result<Option<(String, Json)>, String> {
    let found: Vec<&str> = FORMATS.into_iter().filter(|k| dir.join(format!("{stem}.{k}")).exists()).collect();
    let k = match found[..] {
        [] => return Ok(None),
        [k] => k,
        _ => return Err(format!("more than one of {}: keep one", found.iter().map(|k| format!("{stem}.{k}")).collect::<Vec<_>>().join(", "))),
    };
    let file = format!("{stem}.{k}");
    if std::fs::metadata(dir.join(&file)).map_err(|e| format!("{file}: {e}"))?.len() > MAX_FILE {
        return Err(format!("{file}: bigger than {MAX_FILE} bytes"));
    }
    let text = std::fs::read_to_string(dir.join(&file)).map_err(|e| format!("{file}: {e}"))?;
    tree_of(k, &text).map(|t| Some((file.clone(), t))).map_err(|e| format!("{file}: {e}"))
}

/// A manifest's text, in format `k` (toml, yaml, json), as one tree.
fn tree_of(k: &str, text: &str) -> Result<Json, String> {
    let tree = match k {
        "toml" => toml::from_str::<Json>(text).map_err(|e| e.to_string()),
        "yaml" => serde_yaml_ng::from_str::<Json>(text).map_err(|e| e.to_string()),
        _ => serde_json::from_str::<Json>(text).map_err(|e| e.to_string()),
    };
    tree.map(untoml)
}

/// A TOML datetime written bare comes through as a one-key table: make it
/// the string it is.
fn untoml(v: Json) -> Json {
    match v {
        Json::Object(m) if m.len() == 1 && m.contains_key("$__toml_private_datetime") => m.into_iter().next().unwrap().1,
        Json::Object(m) => Json::Object(m.into_iter().map(|(k, v)| (k, untoml(v))).collect()),
        Json::Array(a) => Json::Array(a.into_iter().map(untoml).collect()),
        v => v,
    }
}

#[cfg(test)]
pub fn load(dir: &Path) -> Result<Option<Manifest>, String> {
    load_env(dir, None)
}

/// Read and check the manifest in `dir` (`None`: there isn't one), as its
/// environment `env` (`None`: the default one). The app's own kinds are its
/// modules: `modules/<kind>.wasm`.
pub fn load_env(dir: &Path, env: Option<&str>) -> Result<Option<Manifest>, String> {
    let Some((file, tree)) = read_one(dir, "combd")? else { return Ok(None) };
    let has_module = |k: &str| module_path(dir, k).is_file();
    in_env(&tree, env, &has_module).map(Some).map_err(|errs| format!("{file}:\n  {}", errs.join("\n  ")))
}

pub fn module_path(dir: &Path, kind: &str) -> std::path::PathBuf {
    dir.join("modules").join(format!("{kind}.wasm"))
}

/// The local `dev` environment: `combd.dev.{toml,yaml,json}` beside the
/// manifest, with `[vars]` and `[secrets]` (by secret name). It holds
/// secrets, so git must not track it.
pub fn load_dev(dir: &Path) -> Result<EnvValues, String> {
    let Some((file, tree)) = read_one(dir, "combd.dev")? else { return Ok(EnvValues::default()) };
    let tracked = std::process::Command::new("git").args(["ls-files", "--error-unmatch", &file]).current_dir(dir).output().is_ok_and(|o| o.status.success());
    if tracked {
        return Err(format!("{file} holds secrets, and git tracks it: git rm --cached {file}, and add it to .gitignore"));
    }
    let obj = tree.as_object().ok_or(format!("{file}: want a table"))?;
    let mut env = EnvValues::default();
    for (k, v) in obj {
        match (k.as_str(), v) {
            ("vars", Json::Object(m)) => env.vars = m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            ("secrets", Json::Object(m)) => {
                for (k, v) in m {
                    let s = v.as_str().ok_or(format!("{file}: secrets.{k}: want a string"))?;
                    env.secrets.insert(k.clone(), s.to_string());
                }
            }
            _ => return Err(format!("{file}: {k}: only [vars] and [secrets] go here")),
        }
    }
    Ok(env)
}

/// The manifest as one of its environments. All of them are checked,
/// whichever is asked for: a mistake in one is found before its deploy.
fn in_env(tree: &Json, env: Option<&str>, has_module: &dyn Fn(&str) -> bool) -> Result<Manifest, Vec<String>> {
    let mut app = tree.clone();
    let envs = match app.as_object_mut().and_then(|t| t.remove("env")) {
        None => Map::new(),
        Some(Json::Object(m)) => m,
        Some(_) => return Err(vec!["env: want a table per environment, like [env.staging]".into()]),
    };
    // Each is a whole check of the manifest: so many, or a small bundle
    // could keep a node busy.
    if envs.len() > MAX_ENVS {
        return Err(vec![format!("env: {} environments: at most {MAX_ENVS}", envs.len())]);
    }
    let base = from_tree(&app, has_module);
    let mut errs = base.as_ref().err().cloned().unwrap_or_default();
    let mut found = None;
    let mut taken: BTreeMap<String, String> = base.iter().flat_map(|m| &m.domains).map(|d| (d.clone(), "the default environment".into())).collect();
    for (name, over) in &envs {
        match environment(&app, base.as_ref().ok(), name, over, has_module) {
            Ok(m) => {
                for d in &m.domains {
                    if let Some(other) = taken.insert(d.clone(), format!("env.{name}")) {
                        errs.push(format!("env.{name}.domains: {d} is {other}'s: each environment has its own"));
                    }
                }
                if env == Some(name) {
                    found = Some(m);
                }
            }
            // What's wrong with the app itself is said once.
            Err(e) => errs.extend(e.into_iter().filter(|e| !base.as_ref().is_err_and(|b| b.contains(e))).map(|e| format!("env.{name}: {}", e.replace("app.domains", "its domains")))),
        }
    }
    if let Some(e) = env.filter(|e| !envs.contains_key(*e)) {
        let has = envs.keys().cloned().collect::<Vec<_>>().join(", ");
        errs.push(format!("no environment {e:?} (it has {})", if has.is_empty() { "none: add [env.<name>]" } else { &has }));
    }
    match base {
        Ok(m) if errs.is_empty() => Ok(found.unwrap_or(m)),
        _ => Err(errs),
    }
}

/// `[env.<name>]` over the app: the same code and processes, with what it
/// says changed. What points at the outside world is never inherited, or a
/// staging that forgot one would quietly use production's: the domains,
/// the vars' defaults, and a pool's `url` written out. (Secrets can't be:
/// each environment's are its own, by the same names.)
fn environment(app: &Json, base: Option<&Manifest>, name: &str, over: &Json, has_module: &dyn Fn(&str) -> bool) -> Result<Manifest, Vec<String>> {
    let Some(over) = over.as_object() else { return Err(vec!["want a table".into()]) };
    let mut errs = vec![];
    if !env_ident(name) {
        errs.push(format!("{name:?}: name it with lowercase letters, digits, - and _ (at most {MAX_ENV})"));
    }
    let mut tree = app.clone();
    if let Some(a) = tree.get_mut("app").and_then(Json::as_object_mut) {
        match over.get("domains") {
            Some(d) if d.as_array().is_none_or(|d| !d.is_empty()) => a.insert("domains".into(), d.clone()),
            _ => {
                errs.push("domains: required: it doesn't inherit [app]'s".into());
                a.remove("domains")
            }
        };
    }
    for (k, v) in over {
        match (k.as_str(), v) {
            ("domains", _) | ("vars", Json::Object(_)) => {}
            ("secrets", _) => errs.push("secrets: an environment has the app's [secrets], with values of its own: set them with combd secret put".into()),
            (ty, Json::Object(procs)) if TYPES.contains(&ty) => {
                for (n, p) in procs {
                    let Some(to) = tree.get_mut(ty).and_then(|t| t.get_mut(n)).filter(|t| t.is_object() && p.is_object()) else {
                        errs.push(format!("{ty}.{n}: want a table that changes the app's [{ty}.{n}]"));
                        continue;
                    };
                    // Flat, so `connection.timeout_ms` changes one setting.
                    let mut flat = BTreeMap::new();
                    flatten("", to, &mut flat);
                    flatten("", p, &mut flat);
                    *to = Json::Object(flat.into_iter().collect());
                }
            }
            ("vars", _) => errs.push("vars: want a table".into()),
            (k, _) => errs.push(format!("{k}: not something an environment changes (domains, vars, {})", TYPES.join(", "))),
        }
    }
    for (n, p) in tree.get("pool").and_then(Json::as_object).into_iter().flatten() {
        let own = over.get("pool").and_then(|t| t.get(n)).is_some_and(|p| p.get("url").is_some());
        if !own && p.get("url").is_some_and(|u| u.is_string() && reference(u).is_none()) {
            errs.push(format!("pool.{n}.url: written out in the app's [pool.{n}], and not inherited: say this environment's in [env.{name}.pool.{n}], or make it a secret"));
        }
    }
    let mut vars = base.map(|b| b.vars.clone()).unwrap_or_default();
    for s in vars.values_mut() {
        s.default = None;
    }
    for (k, v) in over.get("vars").and_then(Json::as_object).filter(|_| base.is_some()).into_iter().flatten() {
        match vars.get_mut(k) {
            None => errs.push(format!("vars.{k}: not declared in the app's [vars]")),
            Some(s) => match check_value(s, v) {
                Ok(()) => (s.default, s.optional) = (Some(v.clone()), false),
                Err(e) => errs.push(format!("vars.{k}: {e}")),
            },
        }
    }
    match from_tree(&tree, has_module) {
        Ok(m) if errs.is_empty() => Ok(Manifest { app: format!("{}@{name}", m.app), vars, ..m }),
        r => {
            errs.extend(r.err().into_iter().flatten());
            Err(errs)
        }
    }
}

/// Each source calls its consumer, and holds a connection of its pool: both
/// know it by its own settings, with no word in their `callers`.
fn sources(processes: &mut BTreeMap<String, Process>, pools: &mut BTreeMap<String, Pool>, secrets: &BTreeMap<String, Spec>, errs: &mut Vec<String>) {
    let all: Vec<(String, Process)> = processes.iter().filter(|(_, p)| p.kind == crate::source::KIND.name).map(|(n, p)| (n.clone(), p.clone())).collect();
    if all.len() > crate::source::MAX_PER_APP {
        errs.push(format!("{} sources: at most {}", all.len(), crate::source::MAX_PER_APP));
    }
    let names: Vec<&String> = all.iter().map(|(n, _)| n).collect();
    for (s, p) in &all {
        let at = format!("durable.{s}");
        let (has, text) = (|k: &str| p.settings.contains_key(k), |k: &str| p.settings.get(k).and_then(Json::as_str).unwrap_or(""));
        if !p.callers.is_empty() {
            errs.push(format!("{at}.callers: nothing calls a source: it runs by itself"));
        }
        let google = has("subscription");
        if [has("channels") || has("patterns"), has("stream"), google].iter().filter(|x| **x).count() != 1 {
            errs.push(format!("{at}: say what to take: channels (and patterns), a stream, or a subscription"));
        }
        if google != has("key") {
            errs.push(format!("{at}.key: a subscription needs one, and nothing else has one: the key of a Google service account"));
        } else if google && !reference(&p.settings["key"]).is_some_and(|n| secrets.contains_key(n)) {
            // (Not what it says: it may be the key itself.)
            errs.push(format!("{at}.key: it must come from the app's [secrets], as \"$NAME\""));
        }
        if google && has("pool") {
            errs.push(format!("{at}.pool: a subscription is Google's: it has no pool"));
        } else if !google && !has("pool") {
            errs.push(format!("{at}.pool: required"));
        }
        if has("group") && !has("stream") {
            errs.push(format!("{at}.group: it goes with a stream"));
        }
        // (One that's missing is said already.)
        let to = text("consumer");
        let kind = processes.get(to).filter(|x| !x.kind.starts_with("combd:")).map(Process::ty);
        match (kind, has("id")) {
            (Some("http"), false) | (Some("durable"), true) => {
                let callers = &mut processes.get_mut(to).unwrap().callers;
                if !callers.contains(s) {
                    callers.push(s.clone());
                }
            }
            (Some("http"), true) => errs.push(format!("{at}.id: {to} is an http process: only a durable one has objects to name")),
            (Some("durable"), false) => errs.push(format!("{at}.id: {to} is durable: which object gets the messages?")),
            _ if has("consumer") => errs.push(format!("{at}.consumer: {to:?}: want an http or a durable process of the app's")),
            _ => {}
        }
        let Some(pool) = pools.get_mut(text("pool")) else {
            if has("pool") {
                errs.push(format!("{at}.pool: {:?}: want a pool of the app's", text("pool")));
            }
            continue;
        };
        if !pool.owners.contains(s) {
            pool.owners.push(s.clone());
        }
        if processes.get(text("pool")).is_some_and(|m| m.kind == "combd:postgres") {
            if has("stream") || has("patterns") {
                errs.push(format!("{at}: {} is Postgres, which has channels only", text("pool")));
            }
            let long = p.settings.get("channels").and_then(Json::as_array).into_iter().flatten().filter_map(Json::as_str).find(|c| c.len() > 63);
            if let Some(c) = long {
                errs.push(format!("{at}.channels: {c:?}: Postgres cuts a name off at 63 bytes"));
            }
        }
    }
    // Each keeps a connection for good.
    for (n, pool) in pools {
        let (held, others): (Vec<_>, Vec<_>) = pool.owners.iter().partition(|o| names.contains(o));
        let max = pool.settings.get("max").map_or(Some(8), Json::as_u64);
        let need = held.len() + usize::from(!others.is_empty());
        if !held.is_empty() && max.is_some_and(|m| need as u64 > m) {
            errs.push(format!("pool.{n}.max: each of its {} sources keeps a connection: want {need} at least", held.len()));
        }
    }
}

/// The longest environment name: with its app's, it goes in file names.
const MAX_ENV: usize = 32;
const MAX_ENVS: usize = 64;

pub fn env_ident(s: &str) -> bool {
    ident(s) && s.len() <= MAX_ENV
}

/// An app's name as the fleet knows it: `shop`, or `shop@staging`. Neither
/// half can have an `@`, so no app can take an environment's name.
pub fn app_ident(s: &str) -> bool {
    match s.split_once('@') {
        Some((app, env)) => ident(app) && env_ident(env),
        None => ident(s),
    }
}

/// The environment in an app's name, if it isn't the default one.
pub fn env_of(app: &str) -> Option<&str> {
    app.split_once('@').map(|(_, env)| env)
}

fn from_tree(tree: &Json, has_module: &dyn Fn(&str) -> bool) -> Result<Manifest, Vec<String>> {
    let mut errs = vec![];
    let empty = Map::new();
    let top = match tree.as_object() {
        Some(t) => t,
        None => return Err(vec!["want a table at the top".into()]),
    };
    for k in top.keys() {
        if !["app", "vars", "secrets", "modules"].contains(&k.as_str()) && !TYPES.contains(&k.as_str()) {
            errs.push(format!("{k}: unknown section (app, vars, secrets, modules, {})", TYPES.join(", ")));
        }
    }
    let table = |k: &str, errs: &mut Vec<String>| -> Map<String, Json> {
        match top.get(k) {
            None => empty.clone(),
            Some(Json::Object(m)) => m.clone(),
            Some(_) => {
                errs.push(format!("{k}: want a table"));
                empty.clone()
            }
        }
    };
    let app = table("app", &mut errs);
    let name = app.get("name").and_then(Json::as_str).unwrap_or_default().to_string();
    if !ident(&name) {
        errs.push(format!("app.name {name:?}: use lowercase letters, digits, - and _ (at most 63)"));
    }
    for k in app.keys().filter(|k| *k != "name" && *k != "domains") {
        errs.push(format!("app.{k}: unknown key"));
    }
    let mut domains = vec![];
    match app.get("domains") {
        None => {}
        Some(Json::Array(list)) => {
            for d in list {
                let ok = d.as_str().filter(|h| parse_route(&format!("{h}/")).is_ok_and(|r| r.host.is_some()));
                match ok {
                    Some(h) if !domains.iter().any(|x: &String| x == h) => domains.push(h.to_string()),
                    Some(h) => errs.push(format!("app.domains: {h} twice")),
                    None => errs.push(format!("app.domains: {d}: want a lowercase host name like shop.example.com")),
                }
            }
        }
        Some(_) => errs.push("app.domains: want a list of host names".into()),
    }
    let specs = |side: Side, sect: &str, errs: &mut Vec<String>| -> BTreeMap<String, Spec> {
        let mut out = BTreeMap::new();
        for (k, v) in table(sect, errs) {
            match spec(side, &k, &v) {
                Ok((n, s)) => {
                    out.insert(n, s);
                }
                Err(e) => errs.push(format!("{sect}.{k}: {e}")),
            }
        }
        out
    };
    let vars = specs(Side::Var, "vars", &mut errs);
    let secrets = specs(Side::Secret, "secrets", &mut errs);
    if vars.len() + secrets.len() > MAX_NAMES {
        errs.push(format!("{} vars and secrets: at most {MAX_NAMES}", vars.len() + secrets.len()));
    }
    for n in vars.keys().filter(|n| secrets.contains_key(*n)) {
        errs.push(format!("{n} is in both [vars] and [secrets]: pick one"));
    }
    let names: BTreeMap<String, Spec> = vars.iter().chain(&secrets).map(|(k, v)| (k.clone(), v.clone())).collect();
    // Processes, a table per type: [http.x], [ws.x], [durable.x], [pool.x].
    // A name is one process, whatever its type.
    let mut procs: BTreeMap<String, (&str, Json)> = BTreeMap::new();
    for ty in TYPES {
        for (n, p) in table(ty, &mut errs) {
            match procs.get(&n) {
                Some((other, _)) => errs.push(format!("{ty}.{n}: {other}.{n} has that name already: a name is one process")),
                None if !p.is_object() => errs.push(format!("{ty}.{n}: want a table")),
                None => {
                    procs.insert(n, (ty, p));
                }
            }
        }
    }
    // The app's own processes: the only ones that can call, or use a pool.
    let user = |n: &str| procs.get(n).is_some_and(|(ty, _)| *ty != "pool");
    let names_of = |at: &str, v: Option<Json>, errs: &mut Vec<String>| -> Vec<String> {
        let Some(v) = v else { return vec![] };
        let Some(list) = v.as_array().and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<Vec<_>>>()) else {
            errs.push(format!("{at}: want a list of process names"));
            return vec![];
        };
        for n in &list {
            if !procs.contains_key(n) {
                errs.push(format!("{at}: no process {n:?}"));
            } else if !user(n) {
                errs.push(format!("{at}: {n} is a pool; only the app's own processes can do this"));
            }
        }
        list
    };
    let mut processes = BTreeMap::new();
    let mut pools = BTreeMap::new();
    let mut seen_routes: BTreeMap<String, String> = BTreeMap::new();
    for (pname, (ty, p)) in &procs {
        let at = format!("{ty}.{pname}");
        if !ident(pname) {
            errs.push(format!("{at}: use lowercase letters, digits, - and _ in names"));
        }
        let mut flat = BTreeMap::new();
        flatten("", p, &mut flat);
        let module = flat.remove("module").and_then(|k| k.as_str().map(String::from)).unwrap_or_default();
        let (routes_v, callers_v, fetch_v, cron_v) = (flat.remove("routes"), flat.remove("callers"), flat.remove("fetch"), flat.remove("cron"));
        if cron_v.is_some() && *ty != "http" {
            errs.push(format!("{at}.cron: only an http process runs on a schedule (an object has its alarm)"));
        }
        let callers = names_of(&format!("{at}.callers"), callers_v, &mut errs);
        let subscribers = if module == crate::topic::KIND.name { names_of(&format!("{at}.subscribers"), flat.remove("subscribers"), &mut errs) } else { vec![] };
        if *ty == "pool" {
            if !POOLABLE.contains(&module.as_str()) {
                errs.push(format!("{at}.module {module:?}: a pool hands out a built-in kind (combd:postgres, combd:redis)"));
                continue;
            }
            if routes_v.is_some() {
                errs.push(format!("{at}.routes: a pool is reached by its callers, not routes"));
            }
            if fetch_v.is_some() {
                errs.push(format!("{at}.fetch: a pool makes no HTTP requests: it's for the app's own processes"));
            }
            // (A source that names it needs no word here.)
            let feeds = |p: &Json| p["module"] == crate::source::KIND.name && p["pool"] == pname.as_str();
            if callers.is_empty() && !procs.values().any(|(ty, p)| *ty == "durable" && feeds(p)) {
                errs.push(format!("{at}.callers: required: which processes may use it"));
            }
            // Its connections' settings and its own, in one table.
            let conn = settings_of(&module);
            let mut both = settings_of("combd:pool");
            both.remove("member");
            both.extend(conn.clone());
            check_settings(&at, &both, &flat, &names, &mut errs);
            let (mine, mut theirs): (BTreeMap<_, _>, BTreeMap<_, _>) = flat.into_iter().partition(|(k, _)| conn.contains_key(k));
            theirs.insert("member".into(), Json::String(pname.clone()));
            processes.insert(pname.clone(), Process { kind: module, settings: mine, routes: vec![], callers: vec![], fetch: vec![], fetch_ca: vec![], cron: vec![], subscribers: vec![] });
            pools.insert(pname.clone(), Pool { settings: theirs, owners: callers });
            continue;
        }
        let builtin = crate::builtin::find(&module).filter(|_| *ty == "durable").is_some();
        if builtin {
            if routes_v.is_some() {
                errs.push(format!("{at}.routes: {module} is reached by its callers, not routes"));
            }
            if fetch_v.is_some() {
                errs.push(format!("{at}.fetch: {module} makes no HTTP requests"));
            }
        } else if !ident(&module) {
            errs.push(format!("{at}.module {module:?}: name one of the app's modules (modules/<module>.wasm)"));
            continue;
        } else if !has_module(&module) {
            errs.push(format!("{at}.module: no module modules/{module}.wasm"));
        }
        if module == crate::cron::KIND.name {
            errs.push(format!("{at}.module: schedules go on the process they run: cron = [\"0 3 * * *\"] on an http process"));
        }
        let takes = if builtin { module.clone() } else { format!("combd:{ty}") };
        check_settings(&at, &settings_of(&takes), &flat, &names, &mut errs);
        let durable = *ty == "durable";
        if *ty == "ws" && routes_v.is_none() {
            errs.push(format!("{at}.routes: a ws process starts when a socket connects: give it a route"));
        }
        let mut routes = vec![];
        if let Some(v) = routes_v {
            match v.as_array().and_then(|a| a.iter().map(Json::as_str).collect::<Option<Vec<_>>>()) {
                None => errs.push(format!("{at}.routes: want a list of routes")),
                Some(list) => {
                    for r in list {
                        match parse_route(r) {
                            Ok(route) => {
                                if durable && !route.segs.contains(&Seg::Param("id".into())) {
                                    errs.push(format!("{at}.routes: {r:?}: a durable object's route names it with :id"));
                                }
                                if let Some(other) = seen_routes.insert(shape(&route), pname.clone()) {
                                    errs.push(format!("{at}.routes: {r:?} is the same route as one of {other}'s"));
                                }
                                routes.push(route);
                            }
                            Err(e) => errs.push(format!("{at}.routes: {r:?}: {e}")),
                        }
                    }
                }
            }
        }
        if flat.get("placement").and_then(Json::as_str) == Some("pin") && !flat.contains_key("pin") {
            errs.push(format!("{at}.pin: placement = \"pin\" needs it: which regions (or areas), e.g. pin = \"fra1\""));
        }
        let (mut fetch, mut fetch_ca) = (vec![], vec![]);
        // Each is a host, or `{ host, ca }`.
        let entry = |v: &Json| match v {
            Json::Object(m) if m.len() == 2 => Some((m.get("host")?.as_str()?.to_string(), Some(m.get("ca")?.clone()))),
            v => Some((v.as_str()?.to_string(), None)),
        };
        match fetch_v.as_ref().map(|v| v.as_array().and_then(|a| a.iter().map(entry).collect::<Option<Vec<_>>>())) {
            None => {}
            Some(None) => errs.push(format!("{at}.fetch: want a list of hosts, like [\"api.example.com\"], each may be {{ host = \"...\", ca = \"$CA\" }}")),
            Some(Some(list)) => {
                for (h, ca) in list {
                    match crate::fetch::rule(&h) {
                        Ok(crate::fetch::Rule::Any) if ca.is_some() => errs.push(format!("{at}.fetch: \"*\": a ca is for the hosts it signs for: name them")),
                        Ok(r) => {
                            if let Some(ca) = ca {
                                // (Its type, as a pool's.)
                                let takes = settings_of("combd:postgres").into_iter().filter(|(k, _)| k == "ca").collect();
                                check_settings(&format!("{at}.fetch: {h:?}"), &takes, &BTreeMap::from([("ca".into(), ca.clone())]), &names, &mut errs);
                                fetch_ca.push((r.clone(), ca));
                            }
                            fetch.push(r);
                        }
                        Err(e) => errs.push(format!("{at}.fetch: {h:?}: {e}")),
                    }
                }
            }
        }
        let mut cron: Vec<String> = vec![];
        match cron_v.as_ref().map(|v| v.as_array().and_then(|a| a.iter().map(Json::as_str).collect::<Option<Vec<_>>>())) {
            None => {}
            Some(None) => errs.push(format!("{at}.cron: want a list of schedules, like [\"0 3 * * *\"]")),
            Some(Some(list)) if list.len() > MAX_CRON => errs.push(format!("{at}.cron: {} schedules: at most {MAX_CRON}", list.len())),
            Some(Some(list)) => {
                for c in list {
                    // One spelling, so the same schedule is the same one.
                    let c = c.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
                    match crate::cron::Schedule::parse(&c) {
                        Err(e) => errs.push(format!("{at}.cron: {e}")),
                        Ok(_) if cron.contains(&c) => errs.push(format!("{at}.cron: {c:?} twice")),
                        Ok(_) => cron.push(c),
                    }
                }
            }
        }
        // How it runs, as the host reads it.
        flat.insert("durable".into(), Json::Bool(durable));
        flat.insert("socket".into(), Json::Bool(*ty == "ws"));
        processes.insert(pname.clone(), Process { kind: module, settings: flat, routes, callers, fetch, fetch_ca, cron, subscribers });
    }
    // A queue calls its consumer, and its dead letters' queue. (Written out:
    // who may reach whom doesn't change with the environment.)
    let queues: Vec<(String, Process)> = processes.iter().filter(|(_, p)| p.kind == crate::queue::KIND.name).map(|(n, p)| (n.clone(), p.clone())).collect();
    for (q, p) in &queues {
        let at = format!("durable.{q}");
        for (k, want) in [("consumer", "an http process of the app's"), ("dead_letter_queue", "another queue of the app's")] {
            let Some(to) = p.settings.get(k) else { continue };
            let is = |x: &Process| if k == "consumer" { x.ty() == "http" } else { x.kind == crate::queue::KIND.name };
            match to.as_str().filter(|to| to != q).and_then(|to| processes.get_mut(to)).filter(|x| is(x)) {
                Some(x) if !x.callers.contains(q) => x.callers.push(q.clone()),
                Some(_) => {}
                None => errs.push(format!("{at}.{k}: {to}: want {want}")),
            }
        }
    }
    // A topic calls its subscribers.
    let topics: Vec<(String, Vec<String>)> = processes.iter().filter(|(_, p)| p.kind == crate::topic::KIND.name).map(|(n, p)| (n.clone(), p.subscribers.clone())).collect();
    for (t, subs) in topics {
        let at = format!("durable.{t}.subscribers");
        if subs.is_empty() {
            errs.push(format!("{at}: required: which processes get its messages"));
        }
        let mut all = vec![];
        for s in subs {
            match processes.get_mut(&s).and_then(|p| crate::topic::subscriber(&s, p).map(|to| (p, to))) {
                Some((_, to)) if all.contains(&to) => errs.push(format!("{at}: {s} twice")),
                Some((p, to)) => {
                    if !p.callers.contains(&t) {
                        p.callers.push(t.clone());
                    }
                    all.push(to);
                }
                None => errs.push(format!("{at}: {s}: want an http process, a durable one, or a queue")),
            }
        }
        processes.get_mut(&t).unwrap().subscribers = all;
    }
    sources(&mut processes, &mut pools, &secrets, &mut errs);
    // Nothing declared that nothing can reach. (A source runs by itself.)
    for (n, (ty, _)) in &procs {
        if let Some(p) = processes.get(n).filter(|p| *ty != "pool" && p.kind != crate::source::KIND.name) {
            if p.routes.is_empty() && p.callers.is_empty() && p.cron.is_empty() {
                errs.push(format!("{ty}.{n}: nothing can reach it (no routes, no callers, and no cron)"));
            }
        }
    }
    // The schedules of them all are one object's (`cron.rs`).
    let cron: Vec<String> = processes.iter().flat_map(|(n, p)| p.cron.iter().map(move |c| format!("{n} {c}"))).collect();
    if !cron.is_empty() {
        for p in processes.values_mut().filter(|p| !p.cron.is_empty()) {
            p.callers.push(crate::cron::PROC.into());
        }
        let settings = BTreeMap::from([("durable".into(), Json::Bool(true)), ("socket".into(), Json::Bool(false))]);
        processes.insert(crate::cron::PROC.into(), Process { kind: crate::cron::KIND.name.into(), settings, routes: vec![], callers: vec![], fetch: vec![], fetch_ca: vec![], cron, subscribers: vec![] });
    }
    for p in processes.values() {
        for r in &p.routes {
            if let Some(h) = r.host.as_ref().filter(|h| !domains.is_empty() && !domains.contains(h)) {
                errs.push(format!("route {}: {h} isn't one of app.domains", r.text));
            }
        }
    }
    // How each module runs: `[modules.<name>] engine = "compiled" | "interpreted"`.
    let mut modules = BTreeMap::new();
    for (m, cfg) in table("modules", &mut errs) {
        if !has_module(&m) {
            errs.push(format!("modules.{m}: no module modules/{m}.wasm"));
            continue;
        }
        let Some(cfg) = cfg.as_object() else {
            errs.push(format!("modules.{m}: want a table"));
            continue;
        };
        for k in cfg.keys().filter(|k| *k != "engine") {
            errs.push(format!("modules.{m}.{k}: unknown key"));
        }
        match cfg.get("engine").map(|e| e.as_str()) {
            None => {}
            Some(Some("compiled")) => {
                modules.insert(m, crate::engine::Kind::Compiled);
            }
            Some(Some("interpreted")) => {
                modules.insert(m, crate::engine::Kind::Interpreted);
            }
            Some(e) => errs.push(format!("modules.{m}.engine {:?}: \"compiled\" or \"interpreted\"", e.unwrap_or("?"))),
        }
    }
    if errs.is_empty() {
        Ok(Manifest { app: name, domains, vars, secrets, processes, pools, modules })
    } else {
        Err(errs)
    }
}

pub(crate) fn parse_route(r: &str) -> Result<Route, String> {
    if r.len() > 256 {
        return Err("longer than 256 bytes".into());
    }
    let (host, path) = match r.find('/') {
        Some(0) => (None, r),
        Some(i) => (Some(&r[..i]), &r[i..]),
        None => return Err("want host/path or /path".into()),
    };
    if let Some(h) = host {
        let label_ok = |l: &str| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if h.len() > 253 || !h.split('.').all(label_ok) {
            return Err(format!("{h:?}: want a lowercase host name like shop.example.com"));
        }
    }
    let mut segs = vec![];
    let parts: Vec<&str> = path[1..].split('/').collect();
    for (i, seg) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        match *seg {
            "" if last => {}
            "" => return Err("an empty segment (//)".into()),
            "*" if last => segs.push(Seg::Rest),
            "*" => return Err("* goes only at the end".into()),
            p if p.starts_with(':') => {
                let n = &p[1..];
                if !ident(n) {
                    return Err(format!("{p}: name it with lowercase letters, digits, - and _"));
                }
                if segs.contains(&Seg::Param(n.into())) {
                    return Err(format!("{p} twice"));
                }
                segs.push(Seg::Param(n.into()));
            }
            p if p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b)) => segs.push(Seg::Lit(p.into())),
            p => return Err(format!("{p:?}: use letters, digits, - . _ ~ in a path")),
        }
    }
    Ok(Route { text: r.to_string(), host: host.map(String::from), segs })
}

/// Two routes with the same shape match the same requests.
fn shape(r: &Route) -> String {
    let segs: Vec<String> = r.segs.iter().map(|s| match s {
        Seg::Lit(l) => l.clone(),
        Seg::Param(_) => ":".into(),
        Seg::Rest => "*".into(),
    }).collect();
    format!("{}/{}", r.host.as_deref().unwrap_or(""), segs.join("/"))
}

pub fn ident(s: &str) -> bool {
    !s.is_empty() && s.len() <= 63 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn env_name(s: &str) -> bool {
    s.bytes().next().is_some_and(|b| b.is_ascii_uppercase() || b == b'_') && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Nested tables to dotted keys: `connection.timeout_ms`.
fn flatten(pre: &str, v: &Json, out: &mut BTreeMap<String, Json>) {
    match v {
        Json::Object(m) => {
            for (k, v) in m {
                flatten(&if pre.is_empty() { k.clone() } else { format!("{pre}.{k}") }, v, out);
            }
        }
        v => {
            out.insert(pre.to_string(), v.clone());
        }
    }
}

/// One var, secret, or setting spec. Returns its name (without `?`).
fn spec(side: Side, key: &str, v: &Json) -> Result<(String, Spec), String> {
    let (name, optional) = match key.strip_suffix('?') {
        Some(n) => (n, true),
        None => (key, false),
    };
    if side != Side::Setting && !env_name(name) {
        return Err("env var names are A-Z, 0-9 and _, not starting with a digit".into());
    }
    if side != Side::Setting && name.starts_with("COMBD_") {
        return Err("COMBD_ names are the host's (COMBD_ORG, COMBD_APP, COMBD_PROCESS, COMBD_NODE)".into());
    }
    let mut s = Spec { ty: Ty::Str, default: None, optional, min: None, max: None, pattern: None, secret: None };
    let infer = |v: &Json| match v {
        Json::String(_) => Some(Ty::Str),
        Json::Bool(_) => Some(Ty::Bool),
        Json::Number(n) if n.is_i64() => Some(Ty::Int),
        Json::Number(_) => Some(Ty::Float),
        _ => None,
    };
    match (side, v) {
        (Side::Secret, Json::String(n)) => s.secret = Some(n.clone()),
        (_, Json::Object(m)) => {
            let mut ty = None;
            for (k, x) in m {
                match k.as_str() {
                    "type" => ty = Some(x.as_str().ok_or("type: want a string")?.to_string()),
                    "default" if side == Side::Secret => return Err("secrets never have defaults: a default would be in git, and in every environment".into()),
                    "default" => s.default = Some(x.clone()),
                    "secret" if side == Side::Secret => s.secret = Some(x.as_str().ok_or("secret: want the secret's name")?.to_string()),
                    "min" => s.min = Some(x.clone()),
                    "max" => s.max = Some(x.clone()),
                    "pattern" => {
                        let p = x.as_str().ok_or("pattern: want a string")?;
                        if p.len() > MAX_PATTERN {
                            return Err(format!("pattern: longer than {MAX_PATTERN} bytes"));
                        }
                        s.pattern = Some(regex::RegexBuilder::new(p).size_limit(1 << 20).build().map_err(|e| format!("pattern: {e}"))?);
                    }
                    "values" => {
                        let vs = x.as_array().filter(|a| !a.is_empty()).ok_or("values: want a list of strings")?;
                        s.ty = Ty::Enum(vs.iter().map(|v| v.as_str().map(String::from).ok_or("values: want a list of strings")).collect::<Result<_, _>>()?);
                    }
                    "description" => {}
                    k => return Err(format!("{k}: unknown key (type, default, min, max, pattern, values, description{})", if side == Side::Secret { ", secret" } else { "" })),
                }
            }
            s.ty = match ty.as_deref() {
                Some("string") => Ty::Str,
                Some("int") => Ty::Int,
                Some("float") => Ty::Float,
                Some("bool") => Ty::Bool,
                Some("datetime") => Ty::Datetime,
                Some("url") => Ty::Url,
                Some("certificate") => Ty::Cert,
                Some("list") if side == Side::Setting => Ty::List,
                Some("enum") if matches!(s.ty, Ty::Enum(_)) => s.ty.clone(),
                Some("enum") => return Err("an enum needs values".into()),
                Some(t) => return Err(format!("type {t:?}: string, int, float, bool, datetime, url, certificate, or enum")),
                None if side == Side::Secret => Ty::Str,
                None => match &s.default {
                    Some(d) => infer(d).ok_or("say its type")?,
                    None => return Err("no default, so say its type".into()),
                },
            };
            if matches!(s.ty, Ty::Enum(_)) != ty.as_deref().is_some_and(|t| t == "enum") {
                return Err("values go with type = \"enum\"".into());
            }
            if side == Side::Secret && s.secret.is_none() {
                return Err("name the secret it comes from: secret = \"...\"".into());
            }
        }
        (Side::Secret, _) => return Err("want the secret's name, or a table with secret = \"...\"".into()),
        (_, d) => {
            s.ty = infer(d).ok_or("no default, so say its type: { type = \"...\" }")?;
            s.default = Some(d.clone());
        }
    }
    if s.secret.as_deref().is_some_and(|n| !crate::secrets::valid_name(n)) {
        return Err("secret names are a-z, 0-9, -, _ and ., up to 128".into());
    }
    for (k, b) in [("min", &s.min), ("max", &s.max)] {
        let Some(b) = b else { continue };
        let ok = match s.ty {
            Ty::Int => b.is_i64(),
            Ty::Float => b.is_number(),
            Ty::Str => b.is_u64(),
            Ty::Datetime => b.as_str().is_some_and(|t| instant(t).is_some()),
            _ => return Err("min and max go with int, float, string (its length), and datetime".into()),
        };
        if !ok {
            return Err(format!("{k}: want {}", match s.ty {
                Ty::Str => "a length (a whole number, 0 or more)",
                Ty::Datetime => "a datetime like 2026-10-15T08:00:00Z",
                Ty::Int => "an int",
                _ => "a number",
            }));
        }
    }
    if s.pattern.is_some() && s.ty != Ty::Str {
        return Err("pattern goes with string".into());
    }
    if s.optional && s.default.is_some() {
        return Err("it has a default, so it's never missing: drop the ?".into());
    }
    if let Some(d) = &s.default {
        check_value(&s, d).map_err(|e| format!("default: {e}"))?;
    }
    Ok((name.to_string(), s))
}

fn ty_name(t: &Ty) -> &'static str {
    match t {
        Ty::Str => "string",
        Ty::Int => "int",
        Ty::Float => "float",
        Ty::Bool => "bool",
        Ty::Datetime => "datetime",
        Ty::Url => "url",
        Ty::Cert => "certificate",
        Ty::List => "a list of text",
        Ty::Enum(_) => "enum",
    }
}

/// A value against its spec: its type, then its limits.
pub fn check_value(s: &Spec, v: &Json) -> Result<(), String> {
    let want = || format!("want {}, got {v}", ty_name(&s.ty));
    match &s.ty {
        Ty::Str | Ty::Datetime | Ty::Url | Ty::Cert => {
            let t = v.as_str().ok_or_else(want)?;
            if t.len() > MAX_VALUE {
                return Err(format!("{} bytes: at most {MAX_VALUE}", t.len()));
            }
            if s.ty == Ty::Datetime {
                let at = instant(t).ok_or_else(|| format!("{t:?}: want a datetime like 2026-10-15T08:00:00Z (RFC 3339, with an offset)"))?;
                let bound = |b: &Option<Json>| b.as_ref().and_then(Json::as_str).and_then(instant);
                if bound(&s.min).is_some_and(|m| at < m) || bound(&s.max).is_some_and(|m| at > m) {
                    return Err(format!("{t:?} is outside {} to {}", s.min.as_ref().and_then(Json::as_str).unwrap_or(".."), s.max.as_ref().and_then(Json::as_str).unwrap_or("..")));
                }
            }
            if s.ty == Ty::Str {
                let n = t.chars().count() as u64;
                if s.min.as_ref().and_then(Json::as_u64).is_some_and(|m| n < m) || s.max.as_ref().and_then(Json::as_u64).is_some_and(|m| n > m) {
                    let show = |b: &Option<Json>| b.as_ref().map_or("..".into(), |b| b.to_string());
                    return Err(format!("{n} characters, want {} to {}", show(&s.min), show(&s.max)));
                }
            }
            if s.ty == Ty::Url && !url(t) {
                return Err(format!("{t:?}: want a URL like scheme://host/..."));
            }
            if s.ty == Ty::Cert {
                crate::tls::trusting(t, false)?;
            }
            if let Some(p) = &s.pattern {
                if !p.is_match(t) {
                    return Err(format!("{t:?} doesn't match {}", p.as_str()));
                }
            }
        }
        Ty::Int => {
            let n = v.as_i64().ok_or_else(want)?;
            limits(s, n as f64)?;
        }
        // JSON can't tell 1 from 1.0, so a whole number is a float too.
        Ty::Float => limits(s, v.as_f64().filter(|_| v.is_number()).ok_or_else(want)?)?,
        Ty::Bool => {
            v.as_bool().ok_or_else(want)?;
        }
        Ty::List => {
            let all = v.as_array().and_then(|a| a.iter().map(Json::as_str).collect::<Option<Vec<_>>>()).ok_or_else(want)?;
            if !(1..=MAX_LIST).contains(&all.len()) || all.iter().any(|t| !(1..=256).contains(&t.len()) || t.contains('\0')) {
                return Err(format!("want 1 to {MAX_LIST} of them, each 1 to 256 bytes"));
            }
        }
        Ty::Enum(vs) => {
            let t = v.as_str().ok_or_else(want)?;
            if !vs.iter().any(|x| x == t) {
                return Err(format!("{t:?}: one of {}", vs.join(", ")));
            }
        }
    }
    Ok(())
}

fn limits(s: &Spec, n: f64) -> Result<(), String> {
    let b = |x: &Option<Json>| x.as_ref().and_then(Json::as_f64);
    if b(&s.min).is_some_and(|m| n < m) || b(&s.max).is_some_and(|m| n > m) {
        let show = |x: &Option<Json>| x.as_ref().map_or("..".into(), |x| x.to_string());
        return Err(format!("{n} is outside {} to {}", show(&s.min), show(&s.max)));
    }
    Ok(())
}

/// An RFC 3339 datetime (offset required) as nanoseconds since 1970 UTC,
/// so two can be compared whatever their offsets.
fn instant(t: &str) -> Option<i128> {
    let b = t.as_bytes();
    let num = |r: std::ops::Range<usize>| t.get(r).filter(|s| s.bytes().all(|c| c.is_ascii_digit())).and_then(|s| s.parse::<i64>().ok());
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d, h, mi, s) = (num(0..4)?, num(5..7)?, num(8..10)?, num(11..13)?, num(14..16)?, num(17..19)?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    if !(1..=12).contains(&mo) || d == 0 || d > days[mo as usize - 1] || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    let mut rest = &t[19..];
    let mut nanos: i128 = 0;
    if let Some(f) = rest.strip_prefix('.') {
        let n = f.bytes().take_while(u8::is_ascii_digit).count();
        if n == 0 {
            return None;
        }
        let digits = &f[..n.min(9)];
        nanos = digits.parse::<i128>().ok()? * 10i128.pow(9 - digits.len() as u32);
        rest = &f[n..];
    }
    let offset = match rest.as_bytes() {
        [b'Z' | b'z'] => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let (oh, om) = (num(t.len() - 5..t.len() - 3)?, num(t.len() - 2..t.len())?);
            if oh > 23 || om > 59 {
                return None;
            }
            (oh * 60 + om) * if *sign == b'+' { 1 } else { -1 }
        }
        _ => return None,
    };
    // Days since 1970 (Howard Hinnant's days_from_civil).
    let (yy, mm) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + s - offset * 60;
    Some(secs as i128 * 1_000_000_000 + nanos)
}

fn url(t: &str) -> bool {
    t.split_once("://").is_some_and(|(scheme, rest)| {
        scheme.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+.-".contains(&b)) && !rest.is_empty() && !rest.contains(char::is_whitespace)
    })
}

/// `"$NAME"`: a reference. `"$$..."`: a literal `$...`.
fn reference(v: &Json) -> Option<&str> {
    v.as_str().and_then(|s| s.strip_prefix('$')).filter(|n| !n.starts_with('$'))
}

fn literal(v: &Json) -> Json {
    match v.as_str().and_then(|s| s.strip_prefix("$$")) {
        Some(s) => Json::String(format!("${s}")),
        None => v.clone(),
    }
}

/// A kind's settings, as written: nothing unknown, nothing required missing,
/// literals of the right type, and references to declared names of the very
/// same type.
fn check_settings(at: &str, schema: &BTreeMap<String, Spec>, got: &BTreeMap<String, Json>, names: &BTreeMap<String, Spec>, errs: &mut Vec<String>) {
    for (k, v) in got {
        let Some(want) = schema.get(k) else {
            errs.push(format!("{at}.{k}: unknown setting (it takes {})", schema.keys().cloned().collect::<Vec<_>>().join(", ")));
            continue;
        };
        match reference(v) {
            Some(n) => match names.get(n) {
                None => errs.push(format!("{at}.{k}: ${n} isn't declared in [vars] or [secrets]")),
                Some(have) => {
                    let same = match (&want.ty, &have.ty) {
                        (Ty::Enum(w), Ty::Enum(h)) => h.iter().all(|x| w.contains(x)),
                        (w, h) => w == h,
                    };
                    if !same {
                        errs.push(format!("{at}.{k}: wants {}, ${n} is {}", ty_name(&want.ty), ty_name(&have.ty)));
                    } else if have.optional && want.default.is_none() && !want.optional {
                        errs.push(format!("{at}.{k}: needs a value, and ${n} is optional"));
                    }
                }
            },
            None => {
                if let Err(e) = check_value(want, &literal(v)) {
                    errs.push(format!("{at}.{k}: {e}"));
                }
            }
        }
    }
    for (k, s) in schema {
        if !s.optional && s.default.is_none() && !got.contains_key(k) {
            errs.push(format!("{at}.{k}: required"));
        }
    }
}

impl Manifest {
    /// A value for var `name`, checked against its type. Text (as a CLI
    /// sends it) is read as that type: `"8"` for an int is 8, `"lots"` is an
    /// error. A secret, or a name that isn't a var, is refused.
    pub fn var_value(&self, name: &str, v: Json) -> Result<Json, String> {
        if self.secrets.contains_key(name) {
            return Err(format!("{name} is a secret: set it as one"));
        }
        let s = self.vars.get(name).ok_or(format!("{name}: not declared in [vars]"))?;
        let v = match (&s.ty, v) {
            (Ty::Int, Json::String(t)) => t.trim().parse::<i64>().map(Json::from).map_err(|_| format!("{name}: want int, got {t:?}"))?,
            (Ty::Float, Json::String(t)) => t.trim().parse::<f64>().ok().and_then(|f| serde_json::Number::from_f64(f).map(Json::Number)).ok_or(format!("{name}: want float, got {t:?}"))?,
            (Ty::Bool, Json::String(t)) => match t.as_str() {
                "true" => Json::Bool(true),
                "false" => Json::Bool(false),
                _ => return Err(format!("{name}: want true or false, got {t:?}")),
            },
            (_, v) => v,
        };
        check_value(s, &v).map_err(|e| format!("{name}: {e}"))?;
        Ok(v)
    }

    /// Check a value for secret `name` (by the secret's name) against every
    /// env var it's for, or with `None`, that none needs it. Errors never
    /// show the value.
    pub fn secret_value(&self, name: &str, v: Option<&str>) -> Result<(), String> {
        let uses: Vec<(&String, &Spec)> = self.secrets.iter().filter(|(_, s)| s.secret.as_deref() == Some(name)).collect();
        if uses.is_empty() {
            return Err(format!("secret {name:?}: not declared in [secrets]"));
        }
        for (k, s) in uses {
            match v {
                Some(v) => check_value(s, &Json::String(v.into())).map_err(|_| format!("{k} (secret {name:?}): that isn't a valid {}", ty_name(&s.ty)))?,
                None if !s.optional => return Err(format!("{k} needs secret {name:?}: deploy a version that doesn't first")),
                None => {}
            }
        }
        Ok(())
    }

    /// Resolve for one environment: its values checked against their types,
    /// every required one set, and every setting checked again with real
    /// values (a var's limits may be wider than its setting's).
    pub fn resolve(&self, env: &EnvValues) -> Result<Resolved, String> {
        let mut errs = vec![];
        let mut values: BTreeMap<&str, Json> = BTreeMap::new();
        for (k, v) in &env.vars {
            match self.vars.get(k) {
                Some(s) => match check_value(s, v) {
                    Ok(()) => {
                        values.insert(k, v.clone());
                    }
                    Err(e) => errs.push(format!("{k}: {e}")),
                },
                None if self.secrets.contains_key(k) => errs.push(format!("{k} is a secret: set it with the secret's name")),
                None => errs.push(format!("{k}: not declared in [vars]")),
            }
        }
        for (k, s) in &self.vars {
            if !values.contains_key(k.as_str()) {
                match &s.default {
                    Some(d) => {
                        values.insert(k, d.clone());
                    }
                    None if !s.optional => errs.push(match env_of(&self.app) {
                        None => format!("{k}: required, and this environment doesn't set it"),
                        Some(e) => format!("{k}: required, and {e} doesn't set it (it doesn't inherit [vars]'s defaults): put it in [env.{e}.vars], or set it with combd vars"),
                    }),
                    None => {}
                }
            }
        }
        for (k, s) in &self.secrets {
            let name = s.secret.as_deref().unwrap();
            match env.secrets.get(name) {
                Some(v) => match check_value(s, &Json::String(v.clone())) {
                    Ok(()) => {
                        values.insert(k, Json::String(v.clone()));
                    }
                    // Never show a secret's value.
                    Err(_) => errs.push(format!("{k} (secret {name:?}): its value isn't a valid {}", ty_name(&s.ty))),
                },
                None if !s.optional => errs.push(match env_of(&self.app) {
                    None => format!("{k}: required, and this environment has no secret {name:?}"),
                    Some(e) => format!("{k}: required, and {e} has no secret {name:?} (each environment has its own): combd secret put <org>/{} {name} <url>", self.app),
                }),
                None => {}
            }
        }
        let fill = |at: &str, kind: &str, got: &BTreeMap<String, Json>, errs: &mut Vec<String>| -> BTreeMap<String, Json> {
            let schema = settings_of(kind);
            let mut out = BTreeMap::new();
            for (k, want) in &schema {
                let v = match got.get(k) {
                    Some(v) => match reference(v) {
                        Some(n) => values.get(n).cloned(),
                        None => Some(literal(v)),
                    },
                    None => None,
                };
                match v.or_else(|| want.default.clone()) {
                    Some(v) => {
                        if let Err(e) = check_value(want, &v) {
                            let secret = got.get(k).and_then(reference).is_some_and(|n| self.secrets.contains_key(n));
                            errs.push(if secret { format!("{at}.{k}: the secret isn't a valid {}", ty_name(&want.ty)) } else { format!("{at}.{k}: {e}") });
                        }
                        out.insert(k.clone(), v);
                    }
                    None if !want.optional => errs.push(format!("{at}.{k}: no value in this environment")),
                    None => {}
                }
            }
            out
        };
        let processes = self
            .processes
            .iter()
            .map(|(n, p)| {
                let at = format!("{}.{n}", p.ty());
                // One combd ships runs as the app's own do, with settings of its own too.
                let mut settings = if p.ty() == "pool" { BTreeMap::new() } else { fill(&at, "combd:user", &p.settings, &mut errs) };
                // An object takes one request at a time, unless it says.
                if p.ty() == "durable" && !p.settings.contains_key("max_concurrent") {
                    settings.insert("max_concurrent".into(), 1.into());
                }
                if p.kind.starts_with("combd:") {
                    settings.extend(fill(&at, &p.kind, &p.settings, &mut errs));
                }
                // One that's optional and not set: the public roots, as if it wasn't there.
                let ca = |v: &Json| reference(v).map_or_else(|| Some(literal(v)), |n| values.get(n).cloned());
                let fetch_ca = p.fetch_ca.iter().filter_map(|(r, v)| Some((r.clone(), ca(v)?))).collect();
                (n.clone(), Process { settings, fetch_ca, ..p.clone() })
            })
            .collect();
        let pools = self.pools.iter().map(|(n, p)| (n.clone(), Pool { settings: fill(&format!("pool.{n}"), "combd:pool", &p.settings, &mut errs), owners: p.owners.clone() })).collect();
        if !errs.is_empty() {
            return Err(errs.join("\n  "));
        }
        let text = |v: &Json| v.as_str().map_or_else(|| v.to_string(), String::from);
        let environ: Vec<(String, String)> = values.iter().map(|(k, v)| (k.to_string(), text(v))).collect();
        let size: usize = environ.iter().map(|(k, v)| k.len() + v.len() + 2).sum();
        if size > MAX_ENVIRON {
            return Err(format!("the env vars come to {size} bytes: at most {MAX_ENVIRON}"));
        }
        Ok(Resolved { environ, processes, pools, modules: self.modules.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp app with these files, and modules `api`, `admin`, and `imager`.
    fn dir(files: &[(&str, &str)]) -> crate::store::tempdir::Dir {
        let d = crate::store::tempdir::Dir::new();
        std::fs::create_dir(d.0.join("modules")).unwrap();
        for m in ["api", "admin", "imager"] {
            std::fs::write(module_path(&d.0, m), b"").unwrap();
        }
        for (n, t) in files {
            std::fs::write(d.0.join(n), t).unwrap();
        }
        d
    }

    const TOML: &str = r#"
[app]
name = "shop"

[vars]
LOG_LEVEL = { type = "enum", values = ["debug", "info"], default = "info" }
PG_MAX = { type = "int", min = 1, max = 1000, default = 8 }
REGION = { type = "string", pattern = "^[a-z]{2}-[a-z]+$" }
"MY_FLAG?" = { type = "bool" }
STARTS = { type = "datetime", default = 2026-10-15T08:00:00Z }

[secrets]
PG_MAIN_URL = { secret = "pg-url", type = "url" }
"SIGNING_KEY?" = "jwt-key"

[http.api]
module = "api"
routes = ["shop.example.com/api/*"]
timeout_ms = 10000

[pool.main]
module = "combd:postgres"
url = "$PG_MAIN_URL"
connection.timeout_ms = 3000
max = "$PG_MAX"
callers = ["api"]
"#;

    const YAML: &str = r#"
app: { name: shop }
vars:
  LOG_LEVEL: { type: enum, values: [debug, info], default: info }
  PG_MAX: { type: int, min: 1, max: 1000, default: 8 }
  REGION: { type: string, pattern: "^[a-z]{2}-[a-z]+$" }
  MY_FLAG?: { type: bool }
  STARTS: { type: datetime, default: "2026-10-15T08:00:00Z" }
secrets:
  PG_MAIN_URL: { secret: pg-url, type: url }
  SIGNING_KEY?: jwt-key
http:
  api: { module: api, routes: [shop.example.com/api/*], timeout_ms: 10000 }
pool:
  main:
    module: combd:postgres
    url: $PG_MAIN_URL
    connection: { timeout_ms: 3000 }
    max: $PG_MAX
    callers: [api]
"#;

    const JSON: &str = r#"{
  "app": {"name": "shop"},
  "vars": {
    "LOG_LEVEL": {"type": "enum", "values": ["debug", "info"], "default": "info"},
    "PG_MAX": {"type": "int", "min": 1, "max": 1000, "default": 8},
    "REGION": {"type": "string", "pattern": "^[a-z]{2}-[a-z]+$"},
    "MY_FLAG?": {"type": "bool"},
    "STARTS": {"type": "datetime", "default": "2026-10-15T08:00:00Z"}
  },
  "secrets": {"PG_MAIN_URL": {"secret": "pg-url", "type": "url"}, "SIGNING_KEY?": "jwt-key"},
  "http": {"api": {"module": "api", "routes": ["shop.example.com/api/*"], "timeout_ms": 10000}},
  "pool": {"main": {"module": "combd:postgres", "url": "$PG_MAIN_URL", "connection": {"timeout_ms": 3000}, "max": "$PG_MAX", "callers": ["api"]}}
}"#;

    fn env(vars: &[(&str, Json)], secrets: &[(&str, &str)]) -> EnvValues {
        EnvValues { vars: vars.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), secrets: secrets.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
    }

    /// Manifests are anyone's text: damaged at random, in all three formats,
    /// the parse and every check (and resolving it) must never panic.
    /// `placement = "pin"` says where: without a `pin`, it's refused.
    #[test]
    fn the_fetch_list_is_each_processs_own() {
        let m = |http: &str, pool: &str| {
            let t = format!("[app]\nname = \"a\"\n[http.api]\nmodule = \"m\"\nroutes = [\"/*\"]\n{http}\n[http.other]\nmodule = \"m\"\nroutes = [\"/o\"]\n[pool.main]\nmodule = \"combd:postgres\"\nurl = \"postgres://h/d\"\ncallers = [\"api\"]\n{pool}");
            from_tree(&tree_of("toml", &t).unwrap(), &|_| true)
        };
        let ok = m("fetch = [\"a.com\", \"*\"]", "").unwrap();
        assert_eq!(ok.processes["api"].fetch, [crate::fetch::rule("a.com").unwrap(), crate::fetch::Rule::Any]);
        assert!(ok.processes["other"].fetch.is_empty(), "nothing unless it says");
        for (http, pool, why) in [("fetch = \"*\"", "", "want a list"), ("fetch = [1]", "", "want a list"), ("fetch = [\"https://a.com\"]", "", "http.api.fetch: \"https://a.com\""), ("", "fetch = [\"*\"]", "a pool makes no HTTP requests")] {
            let errs = m(http, pool).unwrap_err().join("; ");
            assert!(errs.contains(why), "{http} {pool}: {errs}");
        }
    }

    /// A `ca` is a certificate, or a var or secret that is one, and it goes
    /// with its own pool or host.
    #[test]
    fn a_ca_is_a_certificates() {
        let (one, two) = (crate::tls::test_ca::Ca::new().pem(), crate::tls::test_ca::Ca::new().pem());
        let m = |fetch: &str, ca: &str| {
            let t = format!("[app]\nname = \"a\"\n[secrets]\nCA = {{ secret = \"ca\", type = \"certificate\" }}\n\"MAYBE?\" = {{ secret = \"maybe\", type = \"certificate\" }}\nTEXT = \"text\"\n[http.api]\nmodule = \"m\"\nroutes = [\"/*\"]\nfetch = [{fetch}]\n[pool.main]\nmodule = \"combd:postgres\"\nurl = \"postgres://h/d\"\ncallers = [\"api\"]\n{ca}\n[pool.cache]\nmodule = \"combd:redis\"\nurl = \"redis://h\"\ncallers = [\"api\"]");
            from_tree(&tree_of("toml", &t).unwrap(), &|_| true)
        };
        let (host, far) = (crate::fetch::rule("b.com").unwrap(), crate::fetch::rule("sidecar:rec").unwrap());
        let all = m(r#""a.com", { host = "b.com", ca = "$CA" }, { host = "sidecar:rec", ca = "$MAYBE" }"#, "ca = \"$MAYBE\"").unwrap();
        assert_eq!(all.processes["api"].fetch.len(), 3, "each is in the list too");
        let r = all.resolve(&env(&[], &[("ca", &one), ("text", "x"), ("maybe", &two)])).unwrap();
        assert_eq!(r.processes["api"].fetch_ca, [(host.clone(), one.clone().into()), (far, two.clone().into())]);
        let pools = |r: &Resolved| crate::pg::PgCfg::from_manifest(r, "o/a").unwrap().pools.into_iter().map(|p| (p.name, p.ca)).collect::<Vec<_>>();
        assert_eq!(pools(&r), [("o/a/cache".to_string(), None), ("o/a/main".into(), Some(two))], "one pool's isn't the other's");
        let r = all.resolve(&env(&[], &[("ca", &one), ("text", "x")])).unwrap();
        assert_eq!((r.processes["api"].fetch_ca.len(), pools(&r)[1].1.is_none()), (1, true), "not set: the public roots");
        // A bad one is refused as it's set, and it isn't shown.
        assert!(all.secret_value("ca", Some(&one)).is_ok());
        for bad in ["sekret", "", &one[..200]] {
            let e = all.secret_value("ca", Some(bad)).unwrap_err() + &all.resolve(&env(&[], &[("ca", bad), ("text", "x")])).unwrap_err();
            assert!(e.contains("valid certificate") && !e.contains("sekret"), "{e}");
        }
        for (fetch, ca, why) in [
            (r#"{ host = "*", ca = "$CA" }"#, "", "name them"),
            (r#"{ host = "b.com", ca = "$TEXT" }"#, "", "wants certificate, $TEXT is string"),
            (r#"{ host = "b.com", ca = "$NO" }"#, "", "isn't declared"),
            (r#"{ host = "b.com", ca = "ca.pem" }"#, "", "no certificate in it"),
            (r#"{ host = "b.com" }"#, "", "want a list"),
            (r#"{ host = "b.com", verify = false }"#, "", "want a list"),
            (r#"{ host = "b.com", ca = "$CA", verify = false }"#, "", "want a list"),
            (r#"{ host = "https://b.com", ca = "$CA" }"#, "", "want a host"),
            ("", "ca = \"$TEXT\"", "wants certificate"),
            ("", "ca = false", "want certificate"),
            ("", "verify = false", "unknown setting"),
        ] {
            let e = m(fetch, ca).unwrap_err().join("; ");
            assert!(e.contains(why), "{fetch} {ca}: {e}");
        }
    }

    #[test]
    fn a_pin_placement_needs_its_regions() {
        let m = |extra: &str| from_tree(&tree_of("toml", &format!("[app]\nname = \"a\"\n[durable.room]\nmodule = \"m\"\nroutes = [\"/r/:id/*\"]\nplacement = \"pin\"\n{extra}")).unwrap(), &|_| true);
        assert!(m("").err().is_some_and(|e| e.iter().any(|e| e.contains(".pin:"))), "no pin");
        assert!(m("pin = \"eu,nyc3\"\nfallback = \"none\"").is_ok());
        assert!(m("pin = \"EU!\"").is_err(), "not a region's name");
    }

    #[test]
    fn mangled_manifests_never_panic() {
        let e = env(&[("REGION", "us-east".into()), ("PG_MAX", 100.into())], &[("pg-url", "postgres://db/x")]);
        let mut rng = crate::sim::Rng::new(17);
        let with_env = format!("{TOML}[env.staging]\ndomains = [\"shop.example.com\"]\nvars = {{ PG_MAX = 2, LOG_LEVEL = \"debug\", STARTS = 2026-10-15T08:00:00Z }}\n[env.staging.pool.main]\nconnection.retries = 1\n");
        in_env(&tree_of("toml", &with_env).unwrap(), Some("staging"), &|_| true).unwrap();
        for i in 0..30_000 {
            let (k, text) = [("toml", TOML), ("yaml", YAML), ("json", JSON), ("toml", with_env.as_str())][i % 4];
            let b = crate::sim::mangle(&mut rng, text.as_bytes());
            let text = String::from_utf8_lossy(&b).into_owned();
            std::panic::catch_unwind(|| {
                if let Ok(tree) = tree_of(k, &text) {
                    for env in [None, Some("staging")] {
                        if let Ok(m) = in_env(&tree, env, &|_| true) {
                            let _ = m.resolve(&e);
                        }
                    }
                }
            })
            .expect("the manifest checks panicked");
        }
    }

    #[test]
    fn all_three_formats_resolve_the_same() {
        let e = env(&[("REGION", "us-east".into()), ("PG_MAX", 100.into())], &[("pg-url", "postgres://db/x")]);
        let got: Vec<Resolved> = [("combd.toml", TOML), ("combd.yaml", YAML), ("combd.json", JSON)].iter().map(|f| load(&dir(&[*f]).0).unwrap().unwrap().resolve(&e).unwrap()).collect();
        assert_eq!(got[0], got[1]);
        assert_eq!(got[1], got[2]);
        let r = &got[0];
        let pool = &r.pools["main"];
        assert_eq!(pool.owners, ["api"]);
        let pool = &pool.settings;
        assert_eq!((pool["max"].clone(), pool["on_manager_loss"].clone(), pool["wait_ms"].clone()), (100.into(), "finish".into(), 5000.into()));
        let pg = &r.processes["main"];
        let (kind, pg) = (&pg.kind, &pg.settings);
        assert_eq!((kind.as_str(), pg["url"].as_str(), pg["connection.timeout_ms"].as_i64(), pg["connection.retries"].as_i64()), ("combd:postgres", Some("postgres://db/x"), Some(3000), Some(3)));
        let api = &r.processes["api"];
        assert_eq!((api.settings["timeout_ms"].as_i64(), api.settings["max_concurrent"].as_i64(), api.settings["durable"].as_bool()), (Some(10000), Some(32), Some(false)));
        assert_eq!((api.ty(), pg_ty(r)), ("http", "pool"));
        assert_eq!(api.routes[0].host.as_deref(), Some("shop.example.com"));
        assert_eq!(api.routes[0].segs, [Seg::Lit("api".into()), Seg::Rest]);
        let environ: BTreeMap<_, _> = r.environ.iter().cloned().collect();
        assert_eq!(environ["PG_MAX"], "100");
        assert_eq!(environ["LOG_LEVEL"], "info");
        assert_eq!(environ["PG_MAIN_URL"], "postgres://db/x");
        assert!(!environ.contains_key("MY_FLAG") && !environ.contains_key("SIGNING_KEY"), "unset optionals aren't set");
    }

    fn pg_ty(r: &Resolved) -> &'static str {
        r.processes["main"].ty()
    }

    fn errors(manifest: &str) -> String {
        load(&dir(&[("combd.toml", manifest)]).0).unwrap_err()
    }

    #[test]
    fn every_mistake_is_reported() {
        let e = errors(
            r#"
[app]
name = "Shop!"
[vars]
A = { type = "int", default = "x" }
B = {}
"C?" = { type = "int", default = 1 }
D = { type = "string", min = -1, default = "a" }
G = { type = "bool", max = 1, default = true }
E = { type = "enum", default = "a" }
PORT = { type = "int" }
lower = 1
T = { type = "datetime", default = "2026-02-30T00:00:00Z" }
[secrets]
S = { secret = "s", default = "leak" }
PORT = "port"
[pool.pg]
module = "combd:postgres"
url = "$NOPE"
statement_timeout_ms = "$PORT"
connection.timeout_ms = 0
colour = "red"
on_manager_loss = "panic"
[http.x]
module = "mysql"
[extra]
"#,
        );
        for want in [
            "app.name",
            "vars.A: default: want int",
            "vars.B: no default, so say its type",
            "vars.C?: it has a default",
            "vars.D: min: want a length",
            "vars.E: an enum needs values",
            "vars.G: min and max go with int, float, string",
            "vars.lower: env var names",
            "vars.T: default: \"2026-02-30T00:00:00Z\"",
            "secrets.S: secrets never have defaults",
            "PORT is in both [vars] and [secrets]",
            "pool.pg.url: $NOPE isn't declared",
            "pool.pg.connection.timeout_ms: 0 is outside 1 to 600000",
            "pool.pg.colour: unknown setting",
            "pool.pg.on_manager_loss: \"panic\": one of finish, stop",
            "pool.pg.callers: required",
            "http.x.module: no module modules/mysql.wasm",
            "extra: unknown section",
        ] {
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        }
    }

    #[test]
    fn references_must_be_the_same_type_and_set() {
        let base = "[app]\nname = \"a\"\n[http.api]\nmodule = \"api\"\nroutes = [\"/*\"]\n";
        let pool = "[pool.p]\nmodule = \"combd:postgres\"\nurl = \"postgres://x\"\ncallers = [\"api\"]\n";
        // An int var into a url setting: no conversions.
        assert!(errors(&format!("{base}[vars]\nU = 5\n{pool}max = \"$U\"\nwait_ms = \"$W\"\n")).contains("pool.p.wait_ms: $W isn't declared"));
        assert!(errors(&format!("{base}[vars]\nF = 1.5\n{pool}max = \"$F\"\n")).contains("pool.p.max: wants int, $F is float"));
        // An optional var can't fill a required setting.
        let m = "[app]\nname = \"a\"\n[secrets]\n\"U?\" = { secret = \"u\", type = \"url\" }\n[pool.pg]\nmodule = \"combd:postgres\"\nurl = \"$U\"\n";
        assert!(errors(m).contains("pool.pg.url: needs a value, and $U is optional"));
        // A var's own limits may be wider: the environment's value is checked
        // against the setting's too, before anything starts.
        let m = load(&dir(&[("combd.toml", &format!("{base}[vars]\nM = {{ type = \"int\" }}\n{pool}max = \"$M\"\n"))]).0).unwrap().unwrap();
        assert!(m.resolve(&env(&[("M", 0.into())], &[])).unwrap_err().contains("pool.p.max: 0 is outside 1 to 10000"));
        assert!(m.resolve(&env(&[], &[])).unwrap_err().contains("M: required"));
        assert!(m.resolve(&env(&[("M", "lots".into())], &[])).unwrap_err().contains("M: want int"));
        assert!(m.resolve(&env(&[("M", 4.into()), ("N", 1.into())], &[])).unwrap_err().contains("N: not declared"));
        // `$$` is a literal dollar.
        let m = load(&dir(&[("combd.toml", &format!("{base}[pool.p]\nmodule = \"combd:postgres\"\nurl = \"$$x://y\"\ncallers = [\"api\"]\n"))]).0).unwrap_err();
        assert!(m.contains("\"$x://y\": want a URL"), "{m}");
    }

    #[test]
    fn schedules() {
        let app = |cron: &str| format!("[app]\nname = \"a\"\n[http.api]\nmodule = \"api\"\ncron = {cron}\n");
        // A schedule is a way in, like a route. Spaces don't matter.
        let m = load(&dir(&[("combd.toml", &app("[\"0  3 * * *\", \"*/5 * * * mon-fri\"]"))]).0).unwrap().unwrap();
        assert_eq!(m.processes["api"].cron, ["0 3 * * *", "*/5 * * * mon-fri"]);
        assert_eq!(m.resolve(&EnvValues::default()).unwrap().processes["api"].cron.len(), 2);
        for (bad, want) in [
            ("\"0 3 * * *\"", "want a list of schedules"),
            ("[5]", "want a list of schedules"),
            ("[]", "nothing can reach it"),
            ("[\"0 3 * *\"]", "want five fields"),
            ("[\"0 25 * * *\"]", "want 0 to 23"),
            ("[\"0 3 * * *\", \"0 3 *  * *\"]", "twice"),
        ] {
            let e = errors(&app(bad));
            assert!(e.contains(want), "{bad}: {e}");
        }
        let many: Vec<String> = (0..21).map(|m| format!("\"{m} 3 * * *\"")).collect();
        assert!(errors(&app(&format!("[{}]", many.join(",")))).contains("at most 20"));
        assert!(errors("[app]\nname = \"a\"\n[durable.x]\nmodule = \"api\"\nroutes = [\"/x/:id\"]\ncron = [\"0 3 * * *\"]\n").contains("only an http process"));
    }

    #[test]
    fn who_may_reach_whom() {
        let ok = r#"
[app]
name = "shop"
[http.api]
module = "api"
routes = ["shop.example.com/api/*", "/health"]
[http.admin-api]
module = "admin"
routes = ["admin.example.com/*"]
[http.image-maker]
module = "imager"
callers = ["api", "admin-api"]
timeout_ms = 120000
[durable.room]
module = "api"
routes = ["/room/:id/*"]
[ws.chat]
module = "api"
routes = ["/chat"]
hibernate_ms = 0
callers = ["room"]
memory_kb = 256
on_close = "drop"
[pool.pg-pool]
module = "combd:postgres"
url = "postgres://x"
callers = ["api", "admin-api"]
"#;
        let m = load(&dir(&[("combd.toml", ok)]).0).unwrap().unwrap();
        assert_eq!(m.processes["image-maker"].callers, ["api", "admin-api"]);
        assert!(m.processes["image-maker"].routes.is_empty(), "internal only");
        assert_eq!(m.processes["room"].routes[0].segs, [Seg::Lit("room".into()), Seg::Param("id".into()), Seg::Rest]);
        assert_eq!(["api", "room", "chat", "pg-pool"].map(|n| m.processes[n].ty()), ["http", "durable", "ws", "pool"]);
        assert_eq!(m.processes["chat"].settings["memory_kb"], 256, "an optional setting, set");
        assert_eq!(m.processes["chat"].settings["on_close"], "drop");
        assert_eq!((m.pools["pg-pool"].owners.as_slice(), m.pools["pg-pool"].settings["member"].as_str()), (&["api".to_string(), "admin-api".to_string()][..], Some("pg-pool")), "a pool is its own member");
        let e = errors(
            r#"
[app]
name = "shop"
[http.api]
module = "api"
routes = ["/a/:x", "/a/:y", "Bad.Host/x", "/x/*/y", "/q/:x/:x", "no-slash", "/sp ace"]
callers = ["nobody"]
[http.lonely]
module = "admin"
[http.ghost]
module = "nomodule"
routes = ["/g"]
[http.slow]
module = "api"
routes = ["/slow"]
hibernate_ms = 5
[durable.obj]
module = "api"
max_concurrent = 1001
routes = ["/obj/:name"]
[ws.api]
module = "api"
routes = ["/ws"]
[ws.nowhere]
module = "api"
state_kb = 0
[pool.pg]
module = "combd:postgres"
url = "postgres://x"
routes = ["/pg"]
callers = ["pg2", "missing"]
[pool.pg2]
module = "combd:postgres"
url = "postgres://x"
callers = ["lonely"]
[pool.mysql]
module = "combd:mysql"
callers = ["ghost"]
"#,
        );
        for want in [
            "http.api.routes: \"/a/:y\" is the same route as one of api's",
            "\"Bad.Host/x\": \"Bad.Host\": want a lowercase host name",
            "\"/x/*/y\": * goes only at the end",
            "\"/q/:x/:x\": :x twice",
            "\"no-slash\": want host/path or /path",
            "\"/sp ace\"",
            "http.api.callers: no process \"nobody\"",
            "http.lonely: nothing can reach it",
            "http.ghost.module: no module modules/nomodule.wasm",
            "http.slow.hibernate_ms: unknown setting",
            "durable.obj.max_concurrent: 1001 is outside 1 to 1000",
            "durable.obj.routes: \"/obj/:name\": a durable object's route names it with :id",
            "ws.api: http.api has that name already",
            "ws.nowhere.routes: a ws process starts when a socket connects",
            "ws.nowhere.state_kb: 0 is outside 1 to 1024",
            "pool.pg.routes: a pool is reached by its callers, not routes",
            "pool.pg.callers: pg2 is a pool",
            "pool.pg.callers: no process \"missing\"",
            "pool.mysql.module \"combd:mysql\": a pool hands out a built-in kind",
        ] {
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        }
    }

    /// `[modules]`: how each module runs, and nothing it can't say.
    #[test]
    fn modules_say_how_they_run() {
        let ok = "[app]\nname = \"shop\"\n[modules.api]\nengine = \"compiled\"\n[modules.admin]\nengine = \"interpreted\"\n[http.web]\nmodule = \"api\"\nroutes = [\"/\"]\n";
        let m = load(&dir(&[("combd.toml", ok)]).0).unwrap().unwrap();
        assert_eq!(m.modules.get("api"), Some(&crate::engine::Kind::Compiled));
        assert_eq!(m.modules.get("admin"), Some(&crate::engine::Kind::Interpreted));
        assert_eq!(m.modules.get("imager"), None, "not listed: interpreted, for now");
        let e = errors("[app]\nname = \"shop\"\n[modules.ghost]\nengine = \"compiled\"\n[modules.api]\nengine = \"fast\"\n[modules.imager]\nspeed = 1\n[http.web]\nmodule = \"api\"\nroutes = [\"/\"]\n");
        for want in ["modules.ghost: no module modules/ghost.wasm", "modules.api.engine \"fast\": \"compiled\" or \"interpreted\"", "modules.imager.speed: unknown key"] {
            assert!(e.contains(want), "missing {want:?} in:\n{e}");
        }
    }

    #[test]
    fn a_bad_secret_never_shows_its_value() {
        let m = load(&dir(&[("combd.toml", TOML)]).0).unwrap().unwrap();
        let e = m.resolve(&env(&[("REGION", "us-east".into())], &[("pg-url", "hunter2 not a url")])).unwrap_err();
        assert!(e.contains("PG_MAIN_URL (secret \"pg-url\"): its value isn't a valid url") && !e.contains("hunter2"), "{e}");
        assert!(m.resolve(&env(&[("REGION", "US".into())], &[("pg-url", "postgres://x")])).unwrap_err().contains("doesn't match"));
    }

    #[test]
    fn files_one_of_each_and_the_dev_env() {
        assert!(load(&dir(&[]).0).unwrap().is_none());
        assert!(load(&dir(&[("combd.toml", "[app]\nname=\"a\""), ("combd.json", "{}")]).0).unwrap_err().contains("more than one"));
        let d = dir(&[("combd.dev.yaml", "vars: { REGION: us-east }\nsecrets: { pg-url: \"postgres://x\" }\n")]);
        let e = load_dev(&d.0).unwrap();
        assert_eq!((e.vars["REGION"].as_str(), e.secrets["pg-url"].as_str()), (Some("us-east"), "postgres://x"));
        assert!(load_dev(&dir(&[("combd.dev.toml", "[other]\n")]).0).err().unwrap().contains("only [vars] and [secrets]"));
    }

    #[test]
    fn datetimes_are_rfc3339_with_an_offset() {
        for ok in ["2026-10-15T08:00:00Z", "2024-02-29T23:59:60.123+05:30", "2026-01-01t00:00:00-00:00"] {
            assert!(instant(ok).is_some(), "{ok}");
        }
        for bad in ["2026-10-15T08:00:00", "2026-10-15", "2025-02-29T00:00:00Z", "2026-13-01T00:00:00Z", "2026-W42-1T00:00:00Z", "2026-10-15T08:00:00.Z", "2026-10-15T08:00:00+24:00"] {
            assert!(instant(bad).is_none(), "{bad}");
        }
        assert_eq!(instant("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(instant("2000-03-01T00:00:00.5Z"), Some(951_868_800_500_000_000));
        // The same instant, two offsets.
        assert_eq!(instant("2026-10-15T10:00:00+02:00"), instant("2026-10-15T08:00:00Z"));
    }

    #[test]
    fn datetime_and_string_limits() {
        let at = |v: &str| -> Spec { spec(Side::Var, "X", &serde_json::from_str(v).unwrap()).unwrap().1 };
        let d = at(r#"{"type":"datetime","min":"2026-01-01T00:00:00Z","max":"2026-12-31T23:59:59Z"}"#);
        assert!(check_value(&d, &"2026-06-01T12:00:00+02:00".into()).is_ok());
        assert!(check_value(&d, &"2026-01-01T00:30:00+01:00".into()).unwrap_err().contains("outside"), "that's 2025-12-31T23:30Z");
        assert!(check_value(&d, &"2027-01-01T00:00:00Z".into()).is_err());
        let s = at(r#"{"type":"string","min":2,"max":3}"#);
        assert!(check_value(&s, &"éé".into()).is_ok(), "characters, not bytes");
        assert!(check_value(&s, &"abcd".into()).unwrap_err().contains("4 characters, want 2 to 3"));
        assert!(spec(Side::Var, "X", &serde_json::from_str(r#"{"type":"datetime","min":"yesterday"}"#).unwrap()).unwrap_err().contains("min: want a datetime"));
        // A hard cap, whatever the spec says.
        let big = at(r#"{"type":"string","max":100000000}"#);
        assert!(check_value(&big, &"x".repeat(MAX_VALUE + 1).into()).unwrap_err().contains("at most"));
        assert!(check_value(&big, &"x".repeat(MAX_VALUE).into()).is_ok());
        let long = Json::String("a".repeat(MAX_PATTERN + 1));
        assert!(spec(Side::Var, "X", &serde_json::json!({ "type": "string", "pattern": long })).unwrap_err().contains("longer than"));
        // No look-around or backreferences, so no pattern can run for long:
        // matching is linear in the text.
        for p in ["^(?=a)a$", "(?<=a)b", r"(a)\1", "(a+)+$"] {
            let r = spec(Side::Var, "X", &serde_json::json!({ "type": "string", "pattern": p }));
            if p == "(a+)+$" {
                // The classic catastrophic pattern compiles, and still runs in no time.
                let t = std::time::Instant::now();
                assert!(check_value(&r.unwrap().1, &format!("{}!", "a".repeat(MAX_VALUE - 1)).into()).is_err());
                assert!(t.elapsed() < std::time::Duration::from_millis(100));
            } else {
                assert!(r.unwrap_err().contains("pattern:"), "{p} must be refused");
            }
        }
    }
}
