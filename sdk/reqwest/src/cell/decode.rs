//! Answers that are packed (`gzip`, `deflate`, `br`), unpacked as they come.

use super::header::{self, HeaderMap, HeaderValue};
use std::io;
#[cfg(any(feature = "gzip", feature = "deflate", feature = "brotli"))]
use std::io::Write;

/// Which of them a client takes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Takes {
    pub gzip: bool,
    pub deflate: bool,
    pub brotli: bool,
}

impl Default for Takes {
    fn default() -> Takes {
        Takes { gzip: cfg!(feature = "gzip"), deflate: cfg!(feature = "deflate"), brotli: cfg!(feature = "brotli") }
    }
}

impl Takes {
    /// What to ask for.
    pub fn header(self) -> Option<HeaderValue> {
        let all: Vec<_> = [(self.gzip, "gzip"), (self.deflate, "deflate"), (self.brotli, "br")].into_iter().filter(|(on, _)| *on).map(|(_, n)| n).collect();
        if all.is_empty() { None } else { HeaderValue::from_str(&all.join(",")).ok() }
    }

    /// How to unpack an answer with `headers`, which then no longer say it's
    /// packed.
    #[allow(unreachable_code)] // with none of them
    pub fn unpack(self, headers: &mut HeaderMap) -> Unpack {
        let how = match headers.get(header::CONTENT_ENCODING).map_or(&b""[..], |v| v.as_bytes()) {
            #[cfg(feature = "gzip")]
            b"gzip" if self.gzip => Unpack::Gzip(Box::new(flate2::write::MultiGzDecoder::new(vec![])), false),
            #[cfg(feature = "deflate")]
            b"deflate" if self.deflate => Unpack::Deflate(Box::new(flate2::write::ZlibDecoder::new(vec![])), false),
            #[cfg(feature = "brotli")]
            b"br" if self.brotli => Unpack::Brotli(Box::new(brotli_decompressor::DecompressorWriter::new(vec![], 4096)), false),
            _ => return Unpack::No,
        };
        headers.remove(header::CONTENT_ENCODING);
        headers.remove(header::CONTENT_LENGTH);
        how
    }
}

/// (The flag: something came.)
pub(crate) enum Unpack {
    No,
    #[cfg(feature = "gzip")]
    Gzip(Box<flate2::write::MultiGzDecoder<Vec<u8>>>, bool),
    #[cfg(feature = "deflate")]
    Deflate(Box<flate2::write::ZlibDecoder<Vec<u8>>>, bool),
    #[cfg(feature = "brotli")]
    Brotli(Box<brotli_decompressor::DecompressorWriter<Vec<u8>>>, bool),
}

impl Unpack {
    pub fn is_none(&self) -> bool {
        matches!(self, Unpack::No)
    }

    /// `b` is next.
    pub fn next(&mut self, b: Vec<u8>) -> io::Result<Vec<u8>> {
        match self {
            Unpack::No => Ok(b),
            #[cfg(feature = "gzip")]
            Unpack::Gzip(d, any) => {
                *any = true;
                d.write_all(&b)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            #[cfg(feature = "deflate")]
            Unpack::Deflate(d, any) => {
                *any = true;
                d.write_all(&b)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
            #[cfg(feature = "brotli")]
            Unpack::Brotli(d, any) => {
                *any = true;
                d.write_all(&b)?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }

    /// That was all: what's left, or an error if there should have been more.
    pub fn end(&mut self) -> io::Result<Vec<u8>> {
        match self {
            #[cfg(feature = "gzip")]
            Unpack::Gzip(d, true) => d.try_finish().map(|()| std::mem::take(d.get_mut())),
            #[cfg(feature = "deflate")]
            Unpack::Deflate(d, true) => d.try_finish().map(|()| std::mem::take(d.get_mut())),
            #[cfg(feature = "brotli")]
            Unpack::Brotli(d, true) => d.close().map(|()| std::mem::take(d.get_mut())),
            _ => Ok(vec![]),
        }
    }
}
