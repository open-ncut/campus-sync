use sha2::{Digest, Sha256};

const RFC4648_LOWER: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Generate a canonical `CIDv1` (raw codec 0x55 + sha2-256 multihash) in multibase base32lower (`bafkrei...`).
#[must_use]
pub fn cid_from_bytes(data: &[u8]) -> String {
    cid_from_sha256(&Sha256::digest(data).into())
}

pub(crate) fn cid_from_sha256(hash: &[u8; 32]) -> String {
    let mut raw = Vec::with_capacity(36);
    raw.extend_from_slice(&[0x01, 0x55, 0x12, 0x20]);
    raw.extend_from_slice(hash);
    let mut out = String::with_capacity(60);
    out.push('b');
    encode_base32(&raw, RFC4648_LOWER, &mut out);
    out
}

pub(crate) fn is_raw_cid(cid: &str) -> bool {
    cid.len() == 59
        && cid.starts_with("bafkrei")
        // The high two bits of this symbol complete the 32-byte digest length.
        && matches!(cid.as_bytes()[7], b'a'..=b'h')
        && cid.bytes().skip(8).all(|b| RFC4648_LOWER.contains(&b))
        && cid.ends_with(['a', 'e', 'i', 'm', 'q', 'u', 'y', '4'])
}

/// Encode bytes as unpadded RFC 4648 lowercase base32 (`a-z2-7`).
#[must_use]
pub fn encode_base32_lower(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 8).div_ceil(5));
    encode_base32(input, RFC4648_LOWER, &mut out);
    out
}

fn encode_base32(input: &[u8], alphabet: &[u8; 32], out: &mut String) {
    let mut buffer: u32 = 0;
    let mut bits_left: u8 = 0;
    for &byte in input {
        buffer = (buffer << 8) | u32::from(byte);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let idx = ((buffer >> bits_left) & 0x1f) as usize;
            out.push(alphabet[idx] as char);
        }
    }
    if bits_left > 0 {
        let idx = ((buffer << (5 - bits_left)) & 0x1f) as usize;
        out.push(alphabet[idx] as char);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cid_matches_open_campus_canonical_format() {
        let cid = cid_from_bytes(b"hello open campus");
        assert!(cid.starts_with("bafkrei"));
        assert_eq!(cid.len(), 59);
        assert!(is_raw_cid(&cid));

        // The same digest with a multihash length of 33 instead of 32.
        let mut wrong_length = cid;
        wrong_length.replace_range(7..8, "o");
        assert!(!is_raw_cid(&wrong_length));
    }
}
