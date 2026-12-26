//! The same tests on the app in a cell: COMBD=path/to/combd cargo test,
//! once `combd build` has built it.

use sqlx::{ConnectOptions, PgPool};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// A combd of one test's own. It stops with the test.
pub struct Cell {
    pub at: String,
    node: Child,
    dir: PathBuf,
}

impl Drop for Cell {
    fn drop(&mut self) {
        drop((self.node.kill(), self.node.wait()));
        if std::thread::panicking() {
            println!("{}", std::fs::read_to_string(self.dir.join("log")).unwrap_or_default());
        }
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

/// combd, if this run is for a cell.
pub fn combd() -> Option<String> {
    std::env::var("COMBD").ok()
}

pub async fn start(combd: &str, db: &PgPool, payments_url: &str) -> Cell {
    // A port that's free now.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let dir = std::env::temp_dir().join(format!("orders-{}-{port}", std::process::id()));
    std::fs::create_dir_all(dir.join("modules")).unwrap();
    std::fs::copy("modules/orders.wasm", dir.join("modules/orders.wasm")).expect("run `combd build` first");
    let toml = std::fs::read_to_string("combd.toml").unwrap().replace("payments.example.com\"]", "127.0.0.1\"]").replace("orders.localhost", "127.0.0.1");
    std::fs::write(dir.join("combd.toml"), toml).unwrap();
    // (What sqlx adds after the ? is only for sqlx.)
    let mut url = db.connect_options().to_url_lossy();
    url.set_query(None);
    let own = format!("[vars]\nPAYMENTS_URL = \"{payments_url}\"\nSITE = \"https://shop.example\"\n[secrets]\npg-url = \"{url}\"\n");
    std::fs::write(dir.join("combd.dev.toml"), own).unwrap();
    let log = std::fs::File::create(dir.join("log")).unwrap();
    let node = Command::new(combd)
        .args(["serve-app", "interp"])
        .args([&dir, &PathBuf::from(port.to_string())])
        .envs([("COMBD_DATA", dir.join("data")), ("COMBD_FETCH_ALLOW", "127.0.0.0/8".into())])
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("combd");
    let mut cell = Cell { at: format!("http://127.0.0.1:{port}"), node, dir };
    let since = std::time::Instant::now();
    while reqwest::get(format!("{}/health", cell.at)).await.is_err() {
        assert!(cell.node.try_wait().unwrap().is_none() && since.elapsed() < Duration::from_secs(60), "combd never listened");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cell
}
