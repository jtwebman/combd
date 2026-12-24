//! render: a picture that takes a lot of CPU, in a CPU worker. See combd.toml.
//!
//!   GET /                                   a page with the picture
//!   GET /mandelbrot.bmp?size=<px>&detail=<n>

use combd_sdk::{cell, Request, Response};

const PAGE: &str = "<!doctype html><title>render</title><img src=\"/mandelbrot.bmp?size=400&detail=300\" alt=\"The Mandelbrot set\">";

fn handle(req: Request) -> Response {
    let n = |name: &str, or: u32, most: u32| req.query(name).and_then(|v| v.parse().ok()).unwrap_or(or).clamp(1, most);
    match (req.method, req.route()) {
        ("GET", "/") => Response::bytes(200, "text/html; charset=utf-8", PAGE),
        ("GET", "/mandelbrot.bmp") => Response::bytes(200, "image/bmp", draw(n("size", 400, 2000), n("detail", 300, 100_000))),
        _ => Response::text(404, "GET / or /mandelbrot.bmp?size=400&detail=300\n"),
    }
}

/// `size` by `size` pixels, each tried up to `detail` times.
fn draw(size: u32, detail: u32) -> Vec<u8> {
    let row = (size * 3).next_multiple_of(4);
    let mut bmp = b"BM".to_vec();
    // The file's size, where the pixels start, then the header: its own
    // size, width, height, one plane of 24 bits, and no compression.
    for v in [54 + row * size, 0, 54, 40, size, size, 1 | 24 << 16, 0, row * size, 0, 0, 0, 0] {
        bmp.extend(v.to_le_bytes());
    }
    for y in 0..size {
        for x in 0..size {
            let at = |v: u32| v as f64 / size as f64 * 2.6 - 1.3;
            let n = escapes(at(x) - 0.7, at(y), detail);
            let shade = if n == detail { 0 } else { 55 + (n * 8 % 200) as u8 };
            bmp.extend([shade, shade / 2, shade / 4]);
        }
        bmp.resize(54 + (row * (y + 1)) as usize, 0);
    }
    bmp
}

fn escapes(cx: f64, cy: f64, detail: u32) -> u32 {
    let (mut x, mut y) = (0.0, 0.0);
    for n in 0..detail {
        if x * x + y * y > 4.0 {
            return n;
        }
        (x, y) = (x * x - y * y + cx, 2.0 * x * y + cy);
    }
    detail
}

cell!(handle);
