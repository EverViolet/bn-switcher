/// Exact 32-bit MurmurHash2 implementation matching `battle.net.dll` (`0x1040c960` / `0x104070e0`).
///
/// Battle.net derives `HKCU\Software\Blizzard Entertainment\Battle.net\UnifiedAuth`
/// registry value names by computing `murmurhash2_32(account_name.as_bytes(), 0)`
/// and formatting the result as 8 uppercase hex digits (`{:08X}`).
pub fn murmurhash2_32(data: &[u8], seed: u32) -> u32 {
    const M: u32 = 0x5bd1_e995;
    const R: u32 = 24;

    let len = data.len() as u32;
    let mut h: u32 = seed ^ len;

    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        let mut k = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        k = k.wrapping_mul(M);
        k ^= k >> R;
        k = k.wrapping_mul(M);

        h = h.wrapping_mul(M);
        h ^= k;
    }

    let rem = chunks.remainder();
    match rem.len() {
        3 => {
            h ^= (rem[2] as u32) << 16;
            h ^= (rem[1] as u32) << 8;
            h ^= rem[0] as u32;
            h = h.wrapping_mul(M);
        }
        2 => {
            h ^= (rem[1] as u32) << 8;
            h ^= rem[0] as u32;
            h = h.wrapping_mul(M);
        }
        1 => {
            h ^= rem[0] as u32;
            h = h.wrapping_mul(M);
        }
        _ => {}
    }

    h ^= h >> 13;
    h = h.wrapping_mul(M);
    h ^= h >> 15;
    h
}

/// Computes the exact 8-character uppercase hex registry value name used by Battle.net's `UnifiedAuth`.
pub fn unified_auth_value_name(account_name: &str) -> String {
    format!("{:08X}", murmurhash2_32(account_name.as_bytes(), 0))
}

/// Returns candidate `UnifiedAuth` registry value names for an account identifier
/// (exact casing first, then lowercase if different).
pub fn unified_auth_candidates(account_name: &str) -> Vec<String> {
    let trimmed = account_name.trim();
    let exact = unified_auth_value_name(trimmed);
    let lower = unified_auth_value_name(&trimmed.to_lowercase());
    if exact == lower {
        vec![exact]
    } else {
        vec![exact, lower]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn murmur2_known_vectors() {
        assert_eq!(murmurhash2_32(b"", 0), 0x0000_0000);
        assert_eq!(murmurhash2_32(b"a", 0), 0x9268_5f5e);
        assert_eq!(murmurhash2_32(b"ab", 0), 0x1aa1_4063);
        assert_eq!(murmurhash2_32(b"abc", 0), 0x1357_7c9b);
        assert_eq!(murmurhash2_32(b"abcd", 0), 0x2687_3021);
        assert_eq!(murmurhash2_32(b"hello world", 0), 0x44a8_1419);
        assert_eq!(unified_auth_value_name("test@example.com"), "1F98E165");
    }

    #[test]
    fn value_name_format_is_uppercase_8_hex() {
        let name = unified_auth_value_name("test@example.com");
        assert_eq!(name.len(), 8);
        assert!(name.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
    }

    #[test]
    fn candidates_deduplicate_lowercase() {
        assert_eq!(unified_auth_candidates("user@example.com").len(), 1);
        assert_eq!(unified_auth_candidates("User@Example.com").len(), 2);
    }
}
