//! Bodies as streams (plan.md, "Bodies as streams"): the parts with no I/O.
//!
//! - `Tx` and `Rx`: the two ends of one body between the node and its cells'
//!   process. The sender may have at most `WINDOW` bytes on their way or
//!   unread; reading makes room for more. Each end checks the other: the
//!   cells' process runs anyone's code.
//! - `Chunked`: a chunked request body (RFC 9112, section 7.1), read
//!   strictly. A body two parsers could read differently is how one request
//!   is smuggled inside another, so what's odd is refused, not repaired.

use std::collections::VecDeque;

/// What a stream may hold at its receiving end.
pub const WINDOW: usize = 256 << 10;

/// The other end broke the rules: its stream is over.
#[derive(Debug, PartialEq, Eq)]
pub struct Broken(pub &'static str);

/// How a body ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// All of it came.
    Whole,
    /// It was cut off: never to be taken for all of it.
    Cut,
}

/// The sending end: how much may go now.
#[derive(Debug)]
pub struct Tx {
    room: usize,
    ended: bool,
}

impl Default for Tx {
    fn default() -> Tx {
        Tx { room: WINDOW, ended: false }
    }
}

impl Tx {
    /// Take up to `want` bytes' worth of room: how many to send now (0: wait
    /// for `more`).
    pub fn take(&mut self, want: usize) -> usize {
        let n = if self.ended { 0 } else { want.min(self.room) };
        self.room -= n;
        n
    }

    pub fn room(&self) -> usize {
        self.room
    }

    /// The other end read `n` bytes.
    pub fn more(&mut self, n: usize) -> Result<(), Broken> {
        match self.room.checked_add(n).filter(|&r| r <= WINDOW) {
            Some(r) => {
                self.room = r;
                Ok(())
            }
            None => Err(Broken("room for more than the window")),
        }
    }

    /// Nothing more goes. False: it had ended already.
    pub fn end(&mut self) -> bool {
        !std::mem::replace(&mut self.ended, true)
    }
}

/// What `Rx::read` found.
#[derive(Debug, PartialEq, Eq)]
pub enum Got {
    /// Bytes, and how much room to tell the sender of (`Tx::more`; 0: not yet).
    Bytes(Vec<u8>, usize),
    /// Nothing yet.
    Wait,
    End(End),
}

/// The receiving end: what has come and isn't read.
#[derive(Debug, Default)]
pub struct Rx {
    held: VecDeque<u8>,
    /// Read, and not told to the sender yet.
    owed: usize,
    end: Option<End>,
}

impl Rx {
    pub fn came(&mut self, b: &[u8]) -> Result<(), Broken> {
        if self.end.is_some() {
            return Err(Broken("bytes after the end"));
        }
        // What's owed is still the sender's to wait for.
        if self.held.len() + self.owed + b.len() > WINDOW {
            return Err(Broken("more than the window"));
        }
        self.held.extend(b);
        Ok(())
    }

    pub fn ended(&mut self, end: End) -> Result<(), Broken> {
        if self.end.is_some() {
            return Err(Broken("two ends"));
        }
        self.end = Some(end);
        Ok(())
    }

    /// Up to `cap` bytes. An end comes after everything before it is read,
    /// and again however often it's asked.
    pub fn read(&mut self, cap: usize) -> Got {
        if self.held.is_empty() {
            return self.end.map_or(Got::Wait, Got::End);
        }
        let n = cap.min(self.held.len());
        let b: Vec<u8> = self.held.drain(..n).collect();
        self.owed += n;
        // Told in halves of the window, not for every small read. A sender
        // never waits on less: with nothing held, it has the other half.
        let told = if self.end.is_none() && self.owed >= WINDOW / 2 { std::mem::take(&mut self.owed) } else { 0 };
        Got::Bytes(b, told)
    }

    /// Bytes held now, for the memory guard.
    #[cfg(test)]
    pub fn held(&self) -> usize {
        self.held.len()
    }
}

/// The longest line in a chunked body: a chunk's size and its extensions, or
/// a trailer; and all the trailers together.
const MAX_LINE: usize = 1 << 10;
const MAX_TRAILERS: usize = 8 << 10;

#[derive(Debug, Clone, Copy, PartialEq)]
enum At {
    /// In a chunk's size line.
    Size,
    /// This many bytes of the chunk to go.
    Data(usize),
    /// At the CRLF after a chunk's data (this many of its bytes seen).
    After(usize),
    /// In the trailers: header lines, then an empty one.
    Trailers,
    Done,
}

/// A chunked body, decoded as it arrives.
#[derive(Debug)]
pub struct Chunked {
    at: At,
    line: Vec<u8>,
    trailers: usize,
}

impl Default for Chunked {
    fn default() -> Chunked {
        Chunked { at: At::Size, line: vec![], trailers: 0 }
    }
}

impl Chunked {
    /// Decode from the front of `b` into `out`, at most `room` bytes of
    /// body. Returns how much of `b` it used: all of it, unless `out` is full
    /// or the body is over (what's after it is the next request's).
    pub fn feed(&mut self, b: &[u8], out: &mut Vec<u8>, mut room: usize) -> Result<usize, Broken> {
        let mut i = 0;
        while i < b.len() && self.at != At::Done {
            match self.at {
                At::Data(left) => {
                    let n = left.min(b.len() - i).min(room);
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&b[i..i + n]);
                    i += n;
                    room -= n;
                    self.at = if n == left { At::After(0) } else { At::Data(left - n) };
                }
                At::After(seen) => {
                    if b[i] != b"\r\n"[seen] {
                        return Err(Broken("a chunk longer than its size"));
                    }
                    i += 1;
                    self.at = if seen == 0 { At::After(1) } else { At::Size };
                }
                At::Size | At::Trailers => {
                    self.line.push(b[i]);
                    i += 1;
                    if self.line.len() > MAX_LINE {
                        return Err(Broken("a line too long"));
                    }
                    if b[i - 1] == b'\n' {
                        let mut line = std::mem::take(&mut self.line);
                        if !line.ends_with(b"\r\n") {
                            return Err(Broken("a line that ends without CR"));
                        }
                        line.truncate(line.len() - 2);
                        if line.iter().any(|&c| c != b'\t' && c.is_ascii_control()) {
                            return Err(Broken("a control character in a line"));
                        }
                        self.line_done(&line)?;
                    }
                }
                At::Done => {}
            }
        }
        Ok(i)
    }

    fn line_done(&mut self, line: &[u8]) -> Result<(), Broken> {
        if self.at == At::Trailers {
            self.trailers += line.len() + 2;
            if self.trailers > MAX_TRAILERS {
                return Err(Broken("too many trailers"));
            }
            if line.is_empty() {
                self.at = At::Done;
            }
            return Ok(());
        }
        // Digits, then nothing or an extension (`;...`), which is ignored.
        // At most 8 digits: no number that could wrap.
        let size = line.split(|&c| c == b';').next().unwrap_or(&[]);
        if size.is_empty() || size.len() > 8 || !size.iter().all(u8::is_ascii_hexdigit) {
            return Err(Broken("a bad chunk size"));
        }
        let n = size.iter().fold(0usize, |n, &c| n * 16 + (c as char).to_digit(16).unwrap() as usize);
        self.at = if n == 0 { At::Trailers } else { At::Data(n) };
        Ok(())
    }

    pub fn done(&self) -> bool {
        self.at == At::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(mut s: u64) -> impl FnMut(usize) -> usize {
        move |n| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % n.max(1) as u64) as usize
        }
    }

    /// What goes over the line, each way in order.
    #[derive(Debug)]
    enum Down {
        Bytes(Vec<u8>),
        End(End),
    }

    /// Both ends, with messages on their way, in random orders: every byte
    /// comes once and in order, the end after all of them, never more held
    /// than the window, and neither end ever finds the other broken. And it
    /// always finishes: nobody waits for room that was never told.
    #[test]
    fn a_stream_brings_every_byte_once_and_then_its_end() {
        for seed in 1..=3000u64 {
            let mut r = rng(seed * 0x9e37_79b9);
            let total = [0, 1, 100, WINDOW - 1, WINDOW, WINDOW + 1, 3 * WINDOW][r(7)];
            let end = if r(4) == 0 { End::Cut } else { End::Whole };
            let (mut tx, mut rx) = (Tx::default(), Rx::default());
            let (mut down, mut up) = (VecDeque::new(), VecDeque::new());
            let (mut sent, mut got) = (0, 0);
            let byte = |i: usize| (i % 251) as u8;
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 200_000, "seed {seed}: stuck at {got} of {total}, {sent} sent");
                match r(4) {
                    0 if sent < total => {
                        let n = tx.take((1 + r(100_000)).min(total - sent));
                        if n > 0 {
                            down.push_back(Down::Bytes((sent..sent + n).map(byte).collect()));
                            sent += n;
                        }
                    }
                    0 if tx.end() => down.push_back(Down::End(end)),
                    1 => match down.pop_front() {
                        Some(Down::Bytes(b)) => rx.came(&b).unwrap(),
                        Some(Down::End(e)) => rx.ended(e).unwrap(),
                        None => {}
                    },
                    2 => {
                        if let Some(n) = up.pop_front() {
                            tx.more(n).unwrap();
                        }
                    }
                    3 => match rx.read(1 + r(80_000)) {
                        Got::Bytes(b, told) => {
                            assert!(!b.is_empty() && b.iter().enumerate().all(|(i, &x)| x == byte(got + i)), "seed {seed}: wrong bytes at {got}");
                            got += b.len();
                            if told > 0 {
                                up.push_back(told);
                            }
                        }
                        Got::Wait => {}
                        Got::End(e) => {
                            assert_eq!((got, e), (total, end), "seed {seed}");
                            break;
                        }
                    },
                    _ => {}
                }
                assert!(rx.held() <= WINDOW);
            }
            assert_eq!(rx.read(1), Got::End(end), "the end stays");
        }
    }

    /// An end that breaks the rules is found out.
    #[test]
    fn a_stream_refuses_what_the_other_end_may_not_do() {
        let mut rx = Rx::default();
        rx.came(&vec![0; WINDOW]).unwrap();
        assert!(rx.came(&[0]).is_err(), "past the window");
        // A small read isn't told yet, so there's no room for the sender to use.
        assert!(matches!(rx.read(10), Got::Bytes(_, 0)));
        assert!(rx.came(&[0]).is_err(), "room it wasn't told of");
        rx.ended(End::Whole).unwrap();
        assert!(rx.came(&[]).is_err() && rx.ended(End::Cut).is_err(), "after the end");
        let mut tx = Tx::default();
        assert!(tx.more(1).is_err() && tx.more(usize::MAX).is_err(), "room nobody took");
        assert_eq!(tx.take(usize::MAX), WINDOW);
        assert!(tx.more(WINDOW + 1).is_err());
        assert!(tx.end() && !tx.end());
        assert_eq!(tx.take(1), 0, "nothing goes after the end");
    }

    /// `b`, in pieces cut at `cuts`; the body, and what was left over.
    fn decode(b: &[u8], cuts: &[usize], room: usize) -> Result<(Vec<u8>, bool, usize), Broken> {
        let (mut c, mut out, mut used, mut have) = (Chunked::default(), vec![], 0, 0);
        for &cut in cuts.iter().chain([&b.len()]) {
            have = cut.max(have);
            while used < have && !c.done() {
                let n = c.feed(&b[used..have], &mut out, room)?;
                used += n;
                if n == 0 {
                    break;
                }
            }
        }
        Ok((out, c.done(), used))
    }

    /// However it's cut up on the way, a chunked body is the same body, and
    /// what's after it isn't touched.
    #[test]
    fn chunks_are_read_the_same_however_they_arrive() {
        let body = b"5\r\nhello\r\n6;name=\"v\"\r\n world\r\n0A\r\n0123\r\n6789\r\n0\r\nx-sum: 1\r\n\r\nGET / HTTP/1.1\r\n\r\n";
        let next = body.len() - b"GET / HTTP/1.1\r\n\r\n".len();
        let want = Ok((b"hello world0123\r\n6789".to_vec(), true, next));
        for i in 0..body.len() {
            for j in i..body.len() {
                assert_eq!(decode(body, &[i, j], usize::MAX), want, "cut at {i}, {j}");
            }
            assert_eq!(decode(body, &[i], 1), want, "a byte of room at a time");
        }
        // Not all here: not done, whatever's missing.
        for i in 0..next {
            assert!(!decode(&body[..i], &[], usize::MAX).unwrap().1, "done after {i} bytes");
        }
    }

    #[test]
    fn odd_chunks_are_refused() {
        for bad in [
            &b"\r\n"[..], b"x\r\n", b"-1\r\n", b"+5\r\nhello", b"0x5\r\nhello", b" 5\r\nhello", b"5 \r\nhello", b"5\nhello", b"5\rhello\n",
            b"5\r\nhello!\r\n", b"5\r\nhello\n0\r\n", b"5\r\nhello0\r\n", b"5\r\nhelloXX0\r\n\r\n", b"5\r\nhello\rX0\r\n\r\n", b"123456789\r\n", b"ffffffffffffffff\r\n", b"5;a\0b\r\nhello", b"0\r\na: b\n\r\n", b"0\r\na\rb: c\r\n\r\n",
        ] {
            assert!(decode(bad, &[], usize::MAX).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        assert!(decode(&[b"5;".to_vec(), vec![b'a'; MAX_LINE]].concat(), &[], usize::MAX).is_err(), "an endless line");
        let many = [b"0\r\n".to_vec(), b"a: 0123456789\r\n".repeat(MAX_TRAILERS / 15 + 1)].concat();
        assert!(decode(&many, &[], usize::MAX).is_err(), "endless trailers");
    }

    /// Noise and near misses: never a panic, never more than the room given,
    /// and the same outcome whole or a byte at a time.
    #[test]
    fn any_bytes_decode_the_same_whole_or_in_pieces() {
        let pieces: [&[u8]; 12] = [b"0", b"5", b"a", b"\r\n", b"\r", b"\n", b";", b"hello", b"0\r\n\r\n", b"5\r\nhello\r\n", b"\0", b"FFFFFFFF"];
        let mut r = rng(0x9e37_79b9_7f4a_7c15);
        let mut finished = 0;
        for _ in 0..50_000 {
            let b: Vec<u8> = (0..1 + r(8)).flat_map(|_| pieces[r(pieces.len())]).copied().collect();
            let whole = decode(&b, &[], usize::MAX);
            let each: Vec<usize> = (0..b.len()).collect();
            assert_eq!(decode(&b, &each, 1), whole, "{:?}", String::from_utf8_lossy(&b));
            finished += matches!(whole, Ok((_, true, _))) as usize;
        }
        assert!(finished > 1000, "only {finished} whole bodies: the pieces don't test much");
    }
}
