//! The native side: `codec <kind>...`, each three times, in ms.
fn main() {
    for kind in std::env::args().skip(1) {
        let ms: Vec<String> = (0..3).map(|_| {
            let t = std::time::Instant::now();
            let r = std::hint::black_box(codec::work(&kind)).expect("a kind");
            format!("{:.0} ms {:?}", t.elapsed().as_secs_f64() * 1e3, r)
        }).collect();
        println!("native {kind}: {}", ms.join(", "));
    }
}
