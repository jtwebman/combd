//! On the real redis and a real connection: each case's result, or the cases
//! named. `--names` says what they're called.
#[cfg(not(target_family = "wasm"))]
fn main() {
    let only: Vec<String> = std::env::args().skip(1).collect();
    if only == ["--names"] {
        return redis_suite::names().iter().for_each(|n| println!("{n}"));
    }
    let url = std::env::var("COMBD_REDIS_TEST").expect("set COMBD_REDIS_TEST");
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    for name in redis_suite::names().into_iter().filter(|n| only.is_empty() || only.iter().any(|o| o == n)) {
        print!("{}", rt.block_on(redis_suite::run(name, &url)));
    }
}

#[cfg(target_family = "wasm")]
fn main() {}
