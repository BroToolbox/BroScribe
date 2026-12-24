//! The HTTP agent of model downloads, remote text embeddings, model lists and
//! HTTP LLM providers. One agent per [`crate::ExecutionContext`] serves every
//! client (connections and TLS configuration reused); certificate
//! verification is always on, against the roots the context chose.

use std::io::Read as _;

use ureq::tls::{RootCerts, TlsConfig};

/// `User-Agent` of every request.
pub const USER_AGENT: &str = concat!("broscribe/", env!("CARGO_PKG_VERSION"));

/// The shared agent: the BroScribe user agent, `roots`, HTTP statuses returned
/// rather than raised. Callers set their timeouts (and status handling, when
/// they want errors) per request.
pub(crate) fn agent(roots: RootCerts) -> ureq::Agent {
    ureq::Agent::config_builder()
        .user_agent(USER_AGENT)
        .tls_config(TlsConfig::builder().root_certs(roots).build())
        .http_status_as_error(false)
        .build()
        .into()
}

/// Whether `url` uses the `https://` scheme (ASCII case-insensitive).
pub(crate) fn is_https(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// Parses a single RFC 9110 entity-tag (`"..."` or `W/"..."`), rejecting
/// wildcards (`*`), whitespace/CTLs, internal `"`, and duplicate `ETag` headers.
pub(crate) fn header_etag(headers: &ureq::http::HeaderMap) -> Option<String> {
    let mut iter = headers.get_all("etag").iter();
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?.trim();
    if raw.len() > 512 {
        return None;
    }
    let opaque = raw.strip_prefix("W/").unwrap_or(raw);
    if opaque.len() >= 2
        && opaque.starts_with('"')
        && opaque.ends_with('"')
        && opaque[1..opaque.len() - 1]
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
    {
        Some(raw.to_owned())
    } else {
        None
    }
}

/// Reads `body` into UTF-8 text while bounding **both** compressed wire bytes
/// (via `ureq`'s inner `LimitReader`) and decompressed output bytes (via an
/// outer `Read::take(limit + 1)`), preventing a small compressed payload from
/// expanding past `limit`.
pub(crate) fn read_bounded_utf8(
    body: &mut ureq::Body,
    limit: u64,
) -> std::result::Result<String, ureq::Error> {
    let cap = limit.saturating_add(1);
    let reader = body.with_config().limit(cap).reader();
    let mut buf = Vec::new();
    reader
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|io_err| match ureq::Error::from(io_err) {
            ureq::Error::BodyExceedsLimit(_) => ureq::Error::BodyExceedsLimit(limit),
            other => other,
        })?;
    if buf.len() as u64 > limit {
        return Err(ureq::Error::BodyExceedsLimit(limit));
    }
    String::from_utf8(buf)
        .map_err(|e| ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
}

#[cfg(test)]
pub(crate) mod test_gzip {
    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bits: u8,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bits: 0,
            }
        }

        /// Writes `count` least-significant bits of `val` LSB-first.
        fn write_lsb(&mut self, val: u32, count: u8) {
            for i in 0..count {
                if (val >> i) & 1 != 0 {
                    self.cur |= 1 << self.bits;
                }
                self.bits += 1;
                if self.bits == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.bits = 0;
                }
            }
        }

        /// Writes `count` bits of `code` MSB-first (RFC 1951 Huffman code order).
        fn write_msb(&mut self, code: u32, count: u8) {
            for i in (0..count).rev() {
                let bit = (code >> i) & 1;
                self.write_lsb(bit, 1);
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.bits > 0 {
                self.bytes.push(self.cur);
            }
            self.bytes
        }
    }

    fn crc32_repeat(byte: u8, len: usize) -> u32 {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        let mut crc = 0xffff_ffffu32;
        for _ in 0..len {
            crc = table[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8);
        }
        !crc
    }

    /// Produces a valid RFC 1952 gzip stream that decompresses to `len` copies
    /// of ASCII `byte` (`0..=143`) using fixed-Huffman LZ77 back-references
    /// (~158:1 compression ratio), with zero external dependencies.
    pub(crate) fn gzip_repeated_ascii(byte: u8, len: usize) -> Vec<u8> {
        assert!(byte <= 143);
        let mut out = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0xff];
        let mut bw = BitWriter::new();
        // BFINAL = 1, BTYPE = 01 (fixed Huffman)
        bw.write_lsb(1, 1);
        bw.write_lsb(0b01, 2);
        let lit_code = 0x30 + u32::from(byte);
        if len > 0 {
            bw.write_msb(lit_code, 8);
            let mut rem = len - 1;
            while rem >= 258 {
                // Length symbol 285 (258 bytes): fixed 8-bit code 0xC5; distance 0 (dist 1): 5-bit 0.
                bw.write_msb(0xc5, 8);
                bw.write_msb(0, 5);
                rem -= 258;
            }
            for _ in 0..rem {
                bw.write_msb(lit_code, 8);
            }
        }
        // End-of-block symbol 256: fixed 7-bit code 0000000.
        bw.write_msb(0, 7);
        out.extend_from_slice(&bw.finish());
        out.extend_from_slice(&crc32_repeat(byte, len).to_le_bytes());
        out.extend_from_slice(&(len as u32).to_le_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    fn serve_gzip(compressed: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                line.clear();
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                compressed.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&compressed);
        });
        format!("http://127.0.0.1:{port}/")
    }

    #[test]
    fn read_bounded_utf8_caps_decompressed_gzip_expansion() {
        let agent = agent(RootCerts::Specific(std::sync::Arc::new(Vec::new())));
        // Valid within limit: 4 KiB decompressed fits inside a 4 KiB cap.
        let ok_gz = test_gzip::gzip_repeated_ascii(b'a', 4096);
        assert!(ok_gz.len() < 512, "highly compressed: {}", ok_gz.len());
        let url = serve_gzip(ok_gz);
        let mut resp = agent.get(&url).call().unwrap();
        let text = read_bounded_utf8(resp.body_mut(), 4096).unwrap();
        assert_eq!(text.len(), 4096);

        // Bomb past limit: ~500 compressed bytes decompressing to 64 KiB must be
        // rejected at the 4 KiB decompressed cap as BodyExceedsLimit.
        let bomb_gz = test_gzip::gzip_repeated_ascii(b'a', 65_536);
        assert!(bomb_gz.len() < 1024, "tiny wire size: {}", bomb_gz.len());
        let url = serve_gzip(bomb_gz);
        let mut resp = agent.get(&url).call().unwrap();
        let err = read_bounded_utf8(resp.body_mut(), 4096).unwrap_err();
        assert!(
            matches!(err, ureq::Error::BodyExceedsLimit(4096)),
            "{err:?}"
        );
    }
}
