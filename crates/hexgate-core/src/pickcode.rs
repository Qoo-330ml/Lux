use crate::error::{HexError, Result};

const PLAIN_ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";

const TABLES: &[(&str, &[u8; 36])] = &[
    ("a", b"fuln1ytpj3smg8d5a094qh7cxkbi62zvewro"),
    ("b", b"sk721n9a0emlfpcrzbqdw3gjh6ty5xui48vo"),
    ("c", b"ywcz3hite6f1j0guoakvdb2ns7p8qr9ml5x4"),
    ("d", b"rq2vl5o7wsken9u8tp4jg3zbyc6xmhifd01a"),
    ("e", b"ljm9eqbcfhw7ktv3x1dgp5ua8y6s4znr2io0"),
    ("fa", b"fumk0ytpj3sng8d5a194qh7cxlbi62zvewro"),
    ("fb", b"sk732o9a1enmfpcrzbqdw4gjh6ty5xui08vl"),
    ("fc", b"ywcz6hite9f4j3gup2kvdb5osal0qr1nm8x7"),
    ("fd", b"on6vl0r2wpkeq9u3ts8jg7zbyc1xmhifd45a"),
    ("fe", b"ljm0es2cfhwakqv6x4dgp8r1by9u7znt5io3"),
];

fn lookup_alphabet(prefix: &str) -> Option<&'static [u8; 36]> {
    TABLES
        .iter()
        .find(|(p, _)| *p == prefix)
        .map(|(_, table)| *table)
}

/// Zero-request local conversion from 115 `pick_code` to numeric `file_id`.
/// Matches Hexgate Go `pickCodeToID` byte-for-byte.
pub fn pick_code_to_id(pick_code: &str) -> Result<i64> {
    if pick_code.is_empty() {
        return Ok(0);
    }
    if !pick_code.is_ascii() {
        return Err(HexError::InvalidInput(format!(
            "non-ASCII pickCode rejected: {pick_code}"
        )));
    }
    let (prefix, cipher_start) = if pick_code.starts_with('f') {
        if pick_code.len() < 6 {
            return Err(HexError::InvalidInput(format!(
                "invalid pickCode: {pick_code}"
            )));
        }
        (&pick_code[..2], 2usize)
    } else {
        (&pick_code[..1], 1usize)
    };

    if pick_code.len() < cipher_start + 4 {
        return Err(HexError::InvalidInput(format!(
            "invalid pickCode: {pick_code}"
        )));
    }

    let table = lookup_alphabet(prefix).ok_or_else(|| {
        HexError::InvalidInput(format!("unsupported pickCode prefix: {prefix}"))
    })?;

    let cipher = &pick_code[cipher_start..pick_code.len() - 4];
    let mut plain = String::with_capacity(cipher.len());
    for byte in cipher.bytes() {
        let idx = PLAIN_ALPHABET
            .iter()
            .position(|&p| p == byte)
            .ok_or_else(|| {
                HexError::InvalidInput(format!("invalid pickCode char: {}", byte as char))
            })?;
        plain.push(table[idx] as char);
    }

    i64::from_str_radix(&plain, 36)
        .map_err(|e| HexError::InvalidInput(format!("invalid decoded pickCode '{plain}': {e}")))
}

pub fn pick_code_to_id_string(pick_code: &str) -> Option<String> {
    let trimmed = pick_code.trim();
    if trimmed.is_empty() {
        return None;
    }
    pick_code_to_id(trimmed)
        .ok()
        .filter(|&id| id > 0)
        .map(|id| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_empty_and_valid_pickcodes() {
        assert_eq!(pick_code_to_id("").unwrap(), 0);
        // For prefix 'a', PLAIN_ALPHABET[10] = 'a' -> table 'a'[10] = 's', '0' -> 'f'
        // Cipher "0" -> "f" in base36 = 15
        assert_eq!(pick_code_to_id("a0xxxx").unwrap(), 15);
        // Prefix 'fa': '0' -> 'f' = 15
        assert_eq!(pick_code_to_id("fa0xxxx").unwrap(), 15);
        assert_eq!(pick_code_to_id_string("a0xxxx").as_deref(), Some("15"));
    }

    #[test]
    fn rejects_invalid_pickcodes() {
        assert!(pick_code_to_id("z12345").is_err());
        assert!(pick_code_to_id("fa12").is_err());
        assert!(pick_code_to_id("a!xxxx").is_err());
        // Non-ASCII UTF-8 must return Err instead of panicking on byte slice boundaries
        assert!(pick_code_to_id("f中xxxx").is_err());
        assert!(pick_code_to_id("中文pickcode").is_err());
        // Empty or zero-decoded pickcode must not map to root dir "0"
        assert!(pick_code_to_id_string("").is_none());
        assert!(pick_code_to_id_string("   ").is_none());
        assert!(pick_code_to_id_string("fd55555555abcd").is_none());
    }

    #[test]
    fn matches_go_pick_code_to_id_vectors_across_all_10_prefixes() {
        // Golden vectors generated directly by Go `drivers/115/internal/p115.pickCodeToID`
        let cases: &[(&str, i64)] = &[
            ("", 0),
            ("a0xxxx", 15),
            ("a1234567890abcd", 3_107_848_666_415_595),
            ("b9z8y7x6w5abcd", 41_378_170_275_383),
            ("c0a1b2c3d4efgh", 97_162_937_903_091),
            ("d5e6f7g8h9ijkl", 16_509_214_118_368),
            ("eabcdef123mnop", 90_869_407_586_577),
            ("fa0xxxx", 15),
            ("fa98765432qrst", 278_013_306_982),
            ("fb1a2b3c4duvwx", 1_617_809_649_937),
            ("fczyxwv987yz01", 620_904_732_005),
            ("fd55555555abcd", 0),
            ("fe10293847efgh", 1_535_990_376_180),
        ];
        for &(pc, expected) in cases {
            assert_eq!(
                pick_code_to_id(pc).unwrap(),
                expected,
                "mismatch for pickCode {pc}"
            );
        }
    }
}
