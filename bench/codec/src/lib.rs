//! The codec trial's work, the same code built native and as a cell: make an
//! input from a seed, encode it, and say how long the result is (and a sum
//! of it, so both can be seen to have done the same).

use combd_sdk::{cell, json, Request, Response};

/// `secs` of 44.1 kHz stereo: four decaying tones and a little noise. No
/// `sin`, so native and Wasm hear the same samples.
fn pcm(secs: usize) -> Vec<i16> {
    let mut seed = 1u32;
    let mut tones = [(0.0f64, 1.0f64, 0.0157f64), (0.0, 0.7, 0.0471), (0.0, 0.4, 0.1303), (0.0, 0.2, 0.4127)];
    let mut out = Vec::with_capacity(secs * 88200);
    for i in 0..secs * 44100 {
        let mut v = 0.0;
        for (s, c, w) in &mut tones {
            // The magic circle: a sine by adding, which doesn't drift.
            *s += *w * *c;
            *c -= *w * *s;
            v += *s;
        }
        let env = 1.0 - (i % 22050) as f64 / 30000.0;
        for side in 0..2 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = (seed >> 20) as f64 - 2048.0;
            out.push((v * env * 6000.0 + noise * (0.1 + side as f64 * 0.05)) as i16);
        }
    }
    out
}

fn photo(w: u32, h: u32) -> image::RgbImage {
    let mut seed = 7u32;
    image::RgbImage::from_fn(w, h, |x, y| {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        let n = (seed >> 28) as u8;
        image::Rgb([(x * 255 / w) as u8 ^ n, (y * 255 / h) as u8 ^ n, ((x / 16 + y / 16) % 2 * 160) as u8 + n])
    })
}

pub fn work(kind: &str) -> Option<(usize, u32)> {
    let out = match kind {
        // The inputs alone, to take off the others.
        "pcm" => pcm(60).iter().flat_map(|s| s.to_le_bytes()).collect(),
        "photo" => photo(4000, 3000).into_raw(),
        "aac" => {
            let mut e = oxideav_aac::encoder::StreamEncoder::new(oxideav_aac::encoder::EncoderConfig::new(44100, 2, 128_000)).unwrap();
            e.encode_all(&pcm(60)).unwrap()
        }
        "flac" => {
            use flacenc::{component::BitRepr, error::Verify};
            let samples: Vec<i32> = pcm(60).into_iter().map(i32::from).collect();
            let cfg = flacenc::config::Encoder::default().into_verified().unwrap();
            let src = flacenc::source::MemSource::from_samples(&samples, 2, 16, 44100);
            let mut sink = flacenc::bitsink::ByteSink::new();
            flacenc::encode_with_fixed_block_size(&cfg, src, cfg.block_size).unwrap().write(&mut sink).unwrap();
            sink.as_slice().to_vec()
        }
        // A 12 MP photo to a 1200-wide JPEG.
        "resize" => {
            let small = image::imageops::resize(&photo(4000, 3000), 1200, 900, image::imageops::FilterType::Lanczos3);
            let mut out = vec![];
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&small).unwrap();
            out
        }
        _ => return None,
    };
    Some((out.len(), out.iter().fold(0u32, |a, b| a.rotate_left(5) ^ *b as u32)))
}

fn handle(req: Request) -> Response {
    match work(req.route().trim_start_matches('/')) {
        Some((len, sum)) => Response::json(200, &json!({ "len": len, "sum": sum })),
        None => Response::text(404, "GET /pcm, /photo, /aac, /flac, or /resize\n"),
    }
}

cell!(handle);
