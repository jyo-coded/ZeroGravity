//! Content identity: SHA-256 of the exact bytes, plus a line-ending-normalised
//! hash for text files that contain CRLF.
//!
//! Why the second hash: a repository cloned on Windows (git's default
//! `core.autocrlf=true`) and the same repository cloned on Linux differ in every
//! text file — CRLF vs LF — while being the same code. Comparing raw bytes only
//! would turn the first connection between those two laptops into hundreds of
//! conflict copies. The normalised hash lets the decision rule recognise them as
//! the same content. Bytes on disk are never rewritten because of it.

use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Git's heuristic: a NUL byte in the first 8000 bytes means binary.
const TEXT_SNIFF: usize = 8000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentId {
    pub hash: String,
    /// `Some` only for text files that actually contain CRLF.
    pub norm_hash: Option<String>,
    pub is_text: bool,
    pub size: u64,
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Incremental content identity: feed bytes as they arrive, read the result
/// once. Lets the engine verify a download while receiving it, instead of
/// re-reading the finished file (which on Windows costs an antivirus scan of a
/// freshly written file — measured at ~7 ms per file, most of a sync's time).
pub struct Identifier {
    raw: Sha256,
    norm: Sha256,
    size: u64,
    sniffed: usize,
    is_text: bool,
    saw_crlf: bool,
    /// A CR at the end of one chunk may pair with an LF at the start of the next.
    pending_cr: bool,
}

impl Default for Identifier {
    fn default() -> Self {
        Identifier {
            raw: Sha256::new(),
            norm: Sha256::new(),
            size: 0,
            sniffed: 0,
            is_text: true,
            saw_crlf: false,
            pending_cr: false,
        }
    }
}

const CR: u8 = 0x0d;
const LF: u8 = 0x0a;

impl Identifier {
    pub fn update(&mut self, chunk: &[u8]) {
        let n = chunk.len();
        if n == 0 {
            return;
        }
        self.raw.update(chunk);
        self.size += n as u64;

        if self.is_text && self.sniffed < TEXT_SNIFF {
            let take = (TEXT_SNIFF - self.sniffed).min(n);
            if chunk[..take].contains(&0) {
                self.is_text = false;
            }
            self.sniffed += take;
        }
        if !self.is_text {
            return;
        }

        let mut start = 0;
        if self.pending_cr {
            if chunk[0] == LF {
                self.saw_crlf = true; // drop the CR, keep the LF
            } else {
                self.norm.update([CR]);
            }
            self.pending_cr = false;
        }
        let mut i = 0;
        while i < n {
            if chunk[i] == CR {
                if i + 1 < n {
                    if chunk[i + 1] == LF {
                        self.norm.update(&chunk[start..i]);
                        self.saw_crlf = true;
                        start = i + 1; // the LF is emitted with the next run
                    }
                } else {
                    self.norm.update(&chunk[start..i]);
                    start = n;
                    self.pending_cr = true;
                }
            }
            i += 1;
        }
        if start < n {
            self.norm.update(&chunk[start..n]);
        }
    }

    pub fn finish(mut self) -> ContentId {
        if self.pending_cr && self.is_text {
            self.norm.update([CR]);
        }
        ContentId {
            hash: hex(&self.raw.finalize()),
            norm_hash: if self.is_text && self.saw_crlf { Some(hex(&self.norm.finalize())) } else { None },
            is_text: self.is_text,
            size: self.size,
        }
    }
}

/// Streaming identity of a reader: one pass, constant memory.
pub fn identify<R: Read>(mut r: R) -> io::Result<ContentId> {
    let mut id = Identifier::default();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        id.update(&buf[..n]);
    }
    Ok(id.finish())
}

pub fn identify_file(path: &Path) -> io::Result<ContentId> {
    identify(File::open(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that returns data in fixed-size pieces, to exercise chunk edges.
    struct Pieces<'a>(&'a [u8], usize);
    impl Read for Pieces<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(self.0.len()).min(out.len());
            out[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    #[test]
    fn crlf_normalises_to_the_lf_hash() {
        let lf = identify(&b"a\nb\nc\n"[..]).unwrap();
        let crlf = identify(&b"a\r\nb\r\nc\r\n"[..]).unwrap();
        assert_ne!(lf.hash, crlf.hash);
        assert_eq!(lf.norm_hash, None, "no CRLF, no second hash");
        assert_eq!(crlf.norm_hash.as_deref(), Some(lf.hash.as_str()));
    }

    #[test]
    fn crlf_split_across_reads_is_handled_at_every_offset() {
        let data = b"line one\r\nline two\r\n\r\nlast\r";
        let want = identify(&data[..]).unwrap();
        for piece in 1..data.len() {
            let got = identify(Pieces(data, piece)).unwrap();
            assert_eq!(got, want, "piece size {piece}");
        }
        // A lone trailing CR is content, not a line ending.
        assert_eq!(
            want.norm_hash.unwrap(),
            identify(&b"line one\nline two\n\nlast\r"[..]).unwrap().hash
        );
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data: Vec<u8> = (0..300_000u32).map(|i| if i % 97 == 0 { b'\r' } else if i % 98 == 0 { b'\n' } else { b'a' + (i % 26) as u8 }).collect();
        let whole = identify(&data[..]).unwrap();
        let mut inc = Identifier::default();
        for chunk in data.chunks(256 * 1024 / 3) {
            inc.update(chunk);
        }
        assert_eq!(inc.finish(), whole);
    }

    #[test]
    fn binary_files_get_no_normalised_hash() {
        let id = identify(&b"\x89PNG\r\n\x1a\n\0\0\0"[..]).unwrap();
        assert!(!id.is_text);
        assert_eq!(id.norm_hash, None);
    }

    #[test]
    fn empty_file_has_the_sha256_of_nothing() {
        let id = identify(&b""[..]).unwrap();
        assert_eq!(id.hash, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(id.size, 0);
        assert!(id.is_text);
    }
}
