//! SHA-256 for content-addressed locks & proof caches, wrapping the RustCrypto `sha2` crate.

use sha2::Digest;

#[derive(Debug, Clone)]
pub struct Sha256 {
    inner: sha2::Sha256,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            inner: sha2::Sha256::new(),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        Digest::update(&mut self.inner, data);
    }

    pub fn finalize(self) -> [u8; 32] {
        Digest::finalize(self.inner).into()
    }

    pub fn finalize_hex(self) -> String {
        to_hex(&self.finalize())
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

pub fn sha256_prefixed(data: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(data))
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn known_answer_vectors() {
        assert_eq!(sha256_hex(b""), EMPTY);
        assert_eq!(sha256_hex(b"abc"), ABC);
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn streaming_equals_one_shot_across_block_boundaries() {
        for len in [0usize, 55, 56, 63, 64, 65, 1000] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let expected = sha256_hex(&data);

            let mut by_byte = Sha256::new();
            for b in &data {
                by_byte.update(std::slice::from_ref(b));
            }
            assert_eq!(by_byte.finalize_hex(), expected, "byte-wise, len {len}");

            let mut by_chunk = Sha256::new();
            for chunk in data.chunks(7) {
                by_chunk.update(chunk);
            }
            assert_eq!(
                by_chunk.finalize_hex(),
                expected,
                "7-byte chunks, len {len}"
            );
        }
    }

    #[test]
    fn prefixed_adds_sha256_scheme() {
        assert_eq!(sha256_prefixed(b"abc"), format!("sha256:{ABC}"));
    }

    #[test]
    fn default_is_empty_and_finalize_matches_hex() {
        assert_eq!(Sha256::default().finalize_hex(), EMPTY);
        let mut h = Sha256::new();
        h.update(b"abc");
        let raw = h.finalize();
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, ABC);
    }
}
