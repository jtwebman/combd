//! `multipart/form-data`

use super::error::{self, Error, Result};
use super::header::HeaderMap;
use super::Body;
use bytes::Bytes;
use futures_util::{stream, Stream, StreamExt};
use http_body_util::BodyExt;
use mime::Mime;
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS, NON_ALPHANUMERIC};
use std::borrow::Cow;
use std::fmt;

type Text = Cow<'static, str>;

pub struct Form {
    boundary: String,
    parts: Vec<(Text, Part)>,
    /// What of a name is escaped, if anything.
    escaped: Option<&'static AsciiSet>,
}

pub struct Part {
    value: Body,
    length: Option<u64>,
    mime: Option<Mime>,
    file_name: Option<Text>,
    headers: HeaderMap,
}

const SEGMENT: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`').add(b'#').add(b'?').add(b'{').add(b'}').add(b'/').add(b'%');
// RFC 8187's attr-char.
const ATTR: &AsciiSet = &NON_ALPHANUMERIC.remove(b'!').remove(b'#').remove(b'$').remove(b'&').remove(b'+').remove(b'-').remove(b'.').remove(b'^').remove(b'_').remove(b'`').remove(b'|').remove(b'~');

impl Default for Form {
    fn default() -> Self {
        Self::new()
    }
}

impl Form {
    pub fn new() -> Form {
        // Of the system's random numbers, by way of std's.
        use std::hash::{BuildHasher, Hasher, RandomState};
        let n = || RandomState::new().build_hasher().finish();
        Form { boundary: format!("{:016x}-{:016x}-{:016x}-{:016x}", n(), n(), n(), n()), parts: vec![], escaped: Some(SEGMENT) }
    }

    pub fn boundary(&self) -> &str {
        &self.boundary
    }

    pub fn text<T: Into<Text>, U: Into<Text>>(self, name: T, value: U) -> Form {
        self.part(name, Part::text(value))
    }

    pub fn part<T: Into<Text>>(mut self, name: T, part: Part) -> Form {
        self.parts.push((name.into(), part));
        self
    }

    /// (An error: a cell has no files.)
    #[cfg(feature = "stream")]
    pub async fn file<T: Into<Text>, U: AsRef<std::path::Path>>(self, name: T, path: U) -> std::io::Result<Form> {
        Ok(self.part(name, Part::file(path).await?))
    }

    pub fn percent_encode_path_segment(mut self) -> Form {
        self.escaped = Some(SEGMENT);
        self
    }

    pub fn percent_encode_attr_chars(mut self) -> Form {
        self.escaped = Some(ATTR);
        self
    }

    pub fn percent_encode_noop(mut self) -> Form {
        self.escaped = None;
        self
    }

    /// What comes before a part's value.
    fn head(&self, name: &str, p: &Part) -> Vec<u8> {
        let name = match self.escaped.map(|set| Cow::from(utf8_percent_encode(name, set))) {
            Some(Cow::Owned(n)) => format!("name*=utf-8''{n}"),
            _ => format!("name=\"{name}\""),
        };
        let mut h = format!("--{}\r\nContent-Disposition: form-data; {name}", self.boundary);
        if let Some(f) = &p.file_name {
            h += &format!("; filename=\"{}\"", f.replace('\\', "\\\\").replace('"', "\\\"").replace('\r', "\\\r").replace('\n', "\\\n"));
        }
        if let Some(m) = &p.mime {
            h += &format!("\r\nContent-Type: {m}");
        }
        let mut h = h.into_bytes();
        for (k, v) in &p.headers {
            h.extend([b"\r\n", k.as_str().as_bytes(), b": ", v.as_bytes()].concat());
        }
        h.extend(b"\r\n\r\n");
        h
    }

    fn end(&self) -> String {
        if self.parts.is_empty() { String::new() } else { format!("--{}--\r\n", self.boundary) }
    }

    /// Of all of it, if every part's is known.
    pub(crate) fn length(&self) -> Option<u64> {
        self.parts.iter().try_fold(self.end().len() as u64, |n, (name, p)| Some(n + self.head(name, p).len() as u64 + p.length.or(p.value.length())? + 2))
    }

    pub(crate) fn into_body(self) -> Body {
        if self.parts.is_empty() { Body::default() } else { Body::stream(self.into_stream()) }
    }

    pub fn into_stream(mut self) -> impl Stream<Item = Result<Bytes>> + Send + Sync {
        let end = self.end();
        let parts: Vec<_> = std::mem::take(&mut self.parts).into_iter().map(|(name, p)| (self.head(&name, &p), p.value)).collect();
        let one = |b: Bytes| stream::iter((!b.is_empty()).then_some(Ok::<_, Error>(b)));
        let all = stream::iter(parts).flat_map(move |(head, value)| one(head.into()).chain(value.into_data_stream()).chain(one("\r\n".into())));
        all.chain(one(end.into()))
    }
}

impl fmt::Debug for Form {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Form").field("boundary", &self.boundary).field("parts", &self.parts).finish()
    }
}

impl Part {
    fn new(value: Body, length: Option<u64>) -> Part {
        Part { value, length, mime: None, file_name: None, headers: HeaderMap::new() }
    }

    pub fn text<T: Into<Text>>(value: T) -> Part {
        Part::new(value.into().into_owned().into(), None)
    }

    pub fn bytes<T: Into<Cow<'static, [u8]>>>(value: T) -> Part {
        Part::new(value.into().into_owned().into(), None)
    }

    pub fn stream<T: Into<Body>>(value: T) -> Part {
        Part::new(value.into(), None)
    }

    pub fn stream_with_length<T: Into<Body>>(value: T, length: u64) -> Part {
        Part::new(value.into(), Some(length))
    }

    /// (An error: a cell has no files.)
    #[cfg(feature = "stream")]
    pub async fn file<T: AsRef<std::path::Path>>(_: T) -> std::io::Result<Part> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "a cell has no files"))
    }

    pub fn mime_str(mut self, mime: &str) -> Result<Part> {
        self.mime = Some(mime.parse().map_err(error::builder)?);
        Ok(self)
    }

    pub fn file_name<T: Into<Text>>(mut self, filename: T) -> Part {
        self.file_name = Some(filename.into());
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Part {
        self.headers = headers;
        self
    }
}

impl fmt::Debug for Part {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Part").field("value", &self.value).field("mime", &self.mime).field("file_name", &self.file_name).field("headers", &self.headers).finish()
    }
}
