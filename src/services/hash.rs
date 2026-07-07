pub(crate) const FNV1A64_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV1A64_PRIME: u64 = 0x100000001b3;

/// Standard FNV-1a 128-bit constants (offset basis / prime). u128 arithmetic is native, so the wider
/// digest stays dependency-free. Used by the content-addressed transcode cache, where a 64-bit key's
/// birthday bound is uncomfortably close given cross-chat reuse of attacker-supplied sticker bytes; a
/// 128-bit digest makes accidental collisions astronomically unlikely and lifts the generic-collision
/// cost to ~2^64. (FNV is still NOT collision-resistant — see the note on the cache's key derivation.)
pub(crate) const FNV1A128_OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
const FNV1A128_PRIME: u128 = 0x0000000001000000000000000000013b;

pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a64_update(FNV1A64_OFFSET_BASIS, bytes)
}

pub(crate) fn fnv1a64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV1A64_PRIME);
    }
    hash
}

/// Fold `bytes` into a running FNV-1a 128-bit digest. Seed with [`FNV1A128_OFFSET_BASIS`] and chain
/// across segments (the result is identical to hashing the concatenation).
pub(crate) fn fnv1a128_update(mut hash: u128, bytes: &[u8]) -> u128 {
    for byte in bytes {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(FNV1A128_PRIME);
    }
    hash
}

pub(crate) fn fnv1a64_tagged_hex(bytes: &[u8]) -> String {
    format!("fnv1a64:{:016x}", fnv1a64(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_returns_offset_basis() {
        assert_eq!(fnv1a64(b""), FNV1A64_OFFSET_BASIS);
    }

    #[test]
    fn known_vector() {
        assert_eq!(fnv1a64(b"hello"), 0xa430d84680aabd0b);
    }

    #[test]
    fn tagged_hex_format() {
        let result = fnv1a64_tagged_hex(b"hello");
        assert!(result.starts_with("fnv1a64:"));
        assert_eq!(result.len(), "fnv1a64:".len() + 16);
    }

    #[test]
    fn update_is_incremental() {
        let full = fnv1a64(b"helloworld");
        let incremental = fnv1a64_update(fnv1a64(b"hello"), b"world");
        assert_eq!(full, incremental);
    }

    #[test]
    fn fnv128_empty_input_returns_offset_basis() {
        assert_eq!(
            fnv1a128_update(FNV1A128_OFFSET_BASIS, b""),
            FNV1A128_OFFSET_BASIS
        );
    }

    #[test]
    fn fnv128_known_vector() {
        // Reference FNV-1a 128-bit digest of "hello", locking the offset basis + prime constants.
        assert_eq!(
            fnv1a128_update(FNV1A128_OFFSET_BASIS, b"hello"),
            0xe3e1efd54283d94f7081314b599d31b3
        );
    }

    #[test]
    fn fnv128_update_is_incremental() {
        let full = fnv1a128_update(FNV1A128_OFFSET_BASIS, b"helloworld");
        let incremental =
            fnv1a128_update(fnv1a128_update(FNV1A128_OFFSET_BASIS, b"hello"), b"world");
        assert_eq!(full, incremental);
    }
}
