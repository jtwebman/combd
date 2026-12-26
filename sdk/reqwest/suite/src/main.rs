//! On the real reqwest: each case's result, or the cases named. `--names` says
//! what they're called, and `--serve` is the server they ask.
#[cfg(not(target_family = "wasm"))]
mod server;

#[cfg(not(target_family = "wasm"))]
fn main() {
    let only: Vec<String> = std::env::args().skip(1).collect();
    match only.first().map(|s| &**s) {
        Some("--names") => return reqwest_suite::names().iter().for_each(|n| println!("{n}")),
        Some("--serve") => return server::serve([28471, 28472]),
        _ => {}
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for name in reqwest_suite::names().into_iter().filter(|n| only.is_empty() || only.iter().any(|o| o == n)) {
        print!("{}", rt.block_on(reqwest_suite::run(name)));
    }
}

#[cfg(target_family = "wasm")]
fn main() {}
