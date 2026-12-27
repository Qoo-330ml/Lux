use std::sync::OnceLock;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hexgate_core::{HexError, Result};
use num_bigint::BigUint;
use rand::RngCore;

pub type Key = [u8; 16];

const RSA_N_HEX: &str = concat!(
    "8686980c0f5a24c4b9d43020cd2c22703ff3f450756529058b1cf88f09b86021",
    "36477198a6e2683149659bd122c33592fdb5ad47944ad1ea4d36c6b172aad633",
    "8c3bb6ac6227502d010993ac967d1aef00f0c8e038de2e4d3bc2ec368af2e9f1",
    "0a6f1eda4f7262f136420c07c331b871bf139f74f3010e3c4fe57df3afb71683"
);

const XOR_KEY_SEED: [u8; 144] = [
    0xf0, 0xe5, 0x69, 0xae, 0xbf, 0xdc, 0xbf, 0x8a, 0x1a, 0x45, 0xe8, 0xbe, 0x7d, 0xa6, 0x73, 0xb8,
    0xde, 0x8f, 0xe7, 0xc4, 0x45, 0xda, 0x86, 0xc4, 0x9b, 0x64, 0x8b, 0x14, 0x6a, 0xb4, 0xf1, 0xaa,
    0x38, 0x01, 0x35, 0x9e, 0x26, 0x69, 0x2c, 0x86, 0x00, 0x6b, 0x4f, 0xa5, 0x36, 0x34, 0x62, 0xa6,
    0x2a, 0x96, 0x68, 0x18, 0xf2, 0x4a, 0xfd, 0xbd, 0x6b, 0x97, 0x8f, 0x4d, 0x8f, 0x89, 0x13, 0xb7,
    0x6c, 0x8e, 0x93, 0xed, 0x0e, 0x0d, 0x48, 0x3e, 0xd7, 0x2f, 0x88, 0xd8, 0xfe, 0xfe, 0x7e, 0x86,
    0x50, 0x95, 0x4f, 0xd1, 0xeb, 0x83, 0x26, 0x34, 0xdb, 0x66, 0x7b, 0x9c, 0x7e, 0x9d, 0x7a, 0x81,
    0x32, 0xea, 0xb6, 0x33, 0xde, 0x3a, 0xa9, 0x59, 0x34, 0x66, 0x3b, 0xaa, 0xba, 0x81, 0x60, 0x48,
    0xb9, 0xd5, 0x81, 0x9c, 0xf8, 0x6c, 0x84, 0x77, 0xff, 0x54, 0x78, 0x26, 0x5f, 0xbe, 0xe8, 0x1e,
    0x36, 0x9f, 0x34, 0x80, 0x5c, 0x45, 0x2c, 0x9b, 0x76, 0xd5, 0x1b, 0x8f, 0xcc, 0xc3, 0xb8, 0xf5,
];

const XOR_CLIENT_KEY: [u8; 12] = [
    0x78, 0x06, 0xad, 0x4c, 0x33, 0x86, 0x5d, 0x18, 0x4c, 0x01, 0x3f, 0x46,
];

struct RsaParams {
    n: BigUint,
    e: BigUint,
    key_len: usize,
}

fn rsa_params() -> &'static RsaParams {
    static PARAMS: OnceLock<RsaParams> = OnceLock::new();
    PARAMS.get_or_init(|| {
        let n = BigUint::parse_bytes(RSA_N_HEX.as_bytes(), 16).expect("valid static RSA modulus");
        let e = BigUint::from(0x10001u32);
        let key_len = (n.bits() as usize) / 8;
        RsaParams { n, e, key_len }
    })
}

pub fn generate_key() -> Key {
    let mut key = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut key);
    key
}

pub fn xor_derive_key(seed: &[u8], size: usize) -> Vec<u8> {
    let mut key = vec![0u8; size];
    for i in 0..size {
        let added = seed[i].wrapping_add(XOR_KEY_SEED[size * i]);
        key[i] = added ^ XOR_KEY_SEED[size * (size - i - 1)];
    }
    key
}

pub fn xor_transform(data: &mut [u8], key: &[u8]) {
    let data_size = data.len();
    let key_size = key.len();
    if key_size == 0 {
        return;
    }
    let m = data_size % 4;
    if m > 0 {
        for i in 0..m {
            data[i] ^= key[i % key_size];
        }
    }
    for i in m..data_size {
        data[i] ^= key[(i - m) % key_size];
    }
}

/// Encode plaintext payload for 115 `proapi.115.com/app/chrome/downurl` & Android download API.
/// Exact byte-compatible implementation of Go `m115.Encode`.
pub fn encode(input: &[u8], key: Key) -> String {
    let mut buf = Vec::with_capacity(16 + input.len());
    buf.extend_from_slice(&key);
    buf.extend_from_slice(input);

    let derived = xor_derive_key(&key, 4);
    xor_transform(&mut buf[16..], &derived);
    buf[16..].reverse();
    xor_transform(&mut buf[16..], &XOR_CLIENT_KEY);

    let encrypted = rsa_encrypt(&buf);
    STANDARD.encode(encrypted)
}

/// Decode response payload from 115 download API using the original request `Key`.
/// Exact byte-compatible implementation of Go `m115.Decode`.
pub fn decode(input: &str, key: Key) -> Result<Vec<u8>> {
    let raw = STANDARD
        .decode(input.trim())
        .map_err(|e| HexError::Crypto(format!("m115 base64 decode failed: {e}")))?;
    let decrypted = rsa_decrypt(&raw);
    if decrypted.len() < 16 {
        return Err(HexError::Crypto(format!(
            "m115 decrypted payload too short: {} bytes",
            decrypted.len()
        )));
    }
    let mut output = decrypted[16..].to_vec();
    let server_key = xor_derive_key(&decrypted[..16], 12);
    xor_transform(&mut output, &server_key);
    output.reverse();
    let client_derived = xor_derive_key(&key, 4);
    xor_transform(&mut output, &client_derived);
    Ok(output)
}

pub fn rsa_encrypt(input: &[u8]) -> Vec<u8> {
    let params = rsa_params();
    let max_slice = params.key_len - 11;
    let mut out = Vec::with_capacity(input.len().div_ceil(max_slice) * params.key_len);
    let mut rng = rand::thread_rng();

    for chunk in input.chunks(max_slice) {
        let pad_size = params.key_len - chunk.len() - 3;
        let mut buf = vec![0u8; params.key_len];
        buf[0] = 0;
        buf[1] = 2;
        let mut rand_pad = vec![0u8; pad_size];
        rng.fill_bytes(&mut rand_pad);
        for (i, b) in rand_pad.into_iter().enumerate() {
            buf[2 + i] = (b % 0xff) + 0x01;
        }
        buf[pad_size + 2] = 0;
        buf[pad_size + 3..].copy_from_slice(chunk);

        let msg = BigUint::from_bytes_be(&buf);
        let ret = msg.modpow(&params.e, &params.n).to_bytes_be();
        if ret.len() < params.key_len {
            out.resize(out.len() + (params.key_len - ret.len()), 0);
        }
        out.extend_from_slice(&ret);
    }
    out
}

pub fn rsa_decrypt(input: &[u8]) -> Vec<u8> {
    let params = rsa_params();
    let mut out = Vec::new();
    for chunk in input.chunks(params.key_len) {
        let msg = BigUint::from_bytes_be(chunk);
        let ret = msg.modpow(&params.e, &params.n).to_bytes_be();
        for (i, &b) in ret.iter().enumerate() {
            if b == 0 && i != 0 {
                out.extend_from_slice(&ret[i + 1..]);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_roundtrip_is_exact() {
        let key: Key = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let payload = br#"{"pickcode":"abc1234567890"}"#;
        let mut buf = payload.to_vec();
        let d4 = xor_derive_key(&key, 4);
        xor_transform(&mut buf, &d4);
        buf.reverse();
        xor_transform(&mut buf, &XOR_CLIENT_KEY);
        // Reverse
        xor_transform(&mut buf, &XOR_CLIENT_KEY);
        buf.reverse();
        xor_transform(&mut buf, &d4);
        assert_eq!(buf, payload);
    }

    #[test]
    fn rsa_encode_produces_valid_base64_blocks() {
        let key = generate_key();
        let encoded = encode(br#"{"pickcode":"test12345"}"#, key);
        let raw = STANDARD.decode(&encoded).unwrap();
        assert_eq!(raw.len(), 128);
    }

    #[test]
    fn matches_go_m115_decode_vector_bit_for_bit() {
        // Golden vector generated directly by Go `m115.Decode` (RSA^E mod N + unpad + XOR)
        let key: Key = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let input_b64 = "IsfsETZbgKXK7xQ5XoOozfIXPGGGq9D1Gj9kia7T+B1CZ4yx1vsgRWqPtNn+I0htkrfcASZLcJW63wQpTnOYveIHLFF2m8DlCi9UeZ7D6A0yV3yhxusQNVp/pMnuEzhdgqfM8RY7YIWqz/QZPmOIrdL3HEFmi7DV+h9EaY6z2P0=";
        let expected_hex = "fd5db97b29f688be1596bd82523bd976bf72cb85590865ecc380cbe44dc91fcc182103b6b6c8c4dbaced4c97c5beb9a74d19515807a36a99207f36e18f598399fca0170625d816d67d15621caa6c9ffc9a9cd39b93f497fdd74a2160af538c28e85a";
        let decoded = decode(input_b64, key).unwrap();
        assert_eq!(hex::encode(&decoded), expected_hex);
    }
}
