use aes::Aes128;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use elliptic_curve::sec1::{FromEncodedPoint, ToEncodedPoint};
use hexgate_core::{HexError, Result};
use p224::{EncodedPoint, PublicKey, ecdh::EphemeralSecret};
use rand::Rng;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

const P224_BASE_LEN: usize = 28;
const CRC_SALT: &[u8] = b"^j>WD3Kr?J2gLFjD4W2y@";

/// 115 server static P-224 uncompressed public key coordinates (X || Y, 56 bytes).
const REMOTE_PUB_KEY_XY: [u8; 56] = [
    0x57, 0xA2, 0x92, 0x57, 0xCD, 0x23, 0x20, 0xE5, 0xD6, 0xD1, 0x43, 0x32, 0x2F, 0xA4, 0xBB, 0x8A,
    0x3C, 0xF9, 0xD3, 0xCC, 0x62, 0x3E, 0xF5, 0xED, 0xAC, 0x62, 0xB7, 0x67, 0x8A, 0x89, 0xC9, 0x1A,
    0x83, 0xBA, 0x80, 0x0D, 0x61, 0x29, 0xF5, 0x22, 0xD0, 0x34, 0xC8, 0x95, 0xDD, 0x24, 0x65, 0x24,
    0x3A, 0xDD, 0xC2, 0x50, 0x95, 0x3B, 0xEE, 0xBA,
];

/// P-224 ECDH + AES-128-CBC + LZ4 cipher for 115 `initupload.php` (v4.0 rapid upload protocol).
pub struct EcdhCipher {
    key: [u8; 16],
    iv: [u8; 16],
    /// 30-byte encoded client public key: `[0x1d, 0x02|0x03, X(28 bytes)]`.
    pub_key: [u8; 30],
}

impl EcdhCipher {
    pub fn new() -> Result<Self> {
        let mut uncompressed = [0u8; 57];
        uncompressed[0] = 0x04;
        uncompressed[1..].copy_from_slice(&REMOTE_PUB_KEY_XY);

        let remote_point = EncodedPoint::from_bytes(uncompressed)
            .map_err(|e| HexError::Crypto(format!("invalid 115 P-224 remote key: {e}")))?;
        let remote_pub: PublicKey = Option::from(PublicKey::from_encoded_point(&remote_point))
            .ok_or_else(|| HexError::Crypto("failed to decode 115 P-224 public key".into()))?;

        let secret = EphemeralSecret::random(&mut rand::thread_rng());
        let local_pub = secret.public_key();
        let compressed = local_pub.to_encoded_point(true);
        let comp_bytes = compressed.as_bytes();
        if comp_bytes.len() != P224_BASE_LEN + 1 {
            return Err(HexError::Crypto(format!(
                "unexpected compressed P-224 key length: {}",
                comp_bytes.len()
            )));
        }

        let mut pub_key = [0u8; 30];
        pub_key[0] = (P224_BASE_LEN + 1) as u8;
        pub_key[1..].copy_from_slice(comp_bytes);

        let shared = secret.diffie_hellman(&remote_pub);
        let shared_bytes = shared.raw_secret_bytes();
        if shared_bytes.len() < 16 {
            return Err(HexError::Crypto("P-224 shared secret too short".into()));
        }

        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        key.copy_from_slice(&shared_bytes[..16]);
        iv.copy_from_slice(&shared_bytes[shared_bytes.len() - 16..]);

        Ok(Self { key, iv, pub_key })
    }

    /// Construct from explicit key/iv/pub_key for deterministic cross-language unit tests.
    pub fn from_parts(key: [u8; 16], iv: [u8; 16], pub_key: [u8; 30]) -> Self {
        Self { key, iv, pub_key }
    }

    /// AES-128-CBC with PKCS#7 padding (matches Go `ec115.EcdhCipher.Encrypt`).
    pub fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; plaintext.len() + 16];
        buf[..plaintext.len()].copy_from_slice(plaintext);
        let ct = Aes128CbcEnc::new(&self.key.into(), &self.iv.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
            .map_err(|e| HexError::Crypto(format!("ec115 encrypt failed: {e}")))?;
        Ok(ct.to_vec())
    }

    /// AES-128-CBC decrypt followed by 2-byte little-endian length + raw LZ4 block decompress.
    /// Matches Go `ec115.EcdhCipher.Decrypt`.
    pub fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        let aligned_len = ciphertext.len() - (ciphertext.len() % 16);
        if aligned_len == 0 {
            return Err(HexError::Crypto(
                "invalid encrypted response: empty body".into(),
            ));
        }

        let mut lz4_block = ciphertext[..aligned_len].to_vec();
        Aes128CbcDec::new(&self.key.into(), &self.iv.into())
            .decrypt_padded_mut::<cbc::cipher::block_padding::NoPadding>(&mut lz4_block)
            .map_err(|e| HexError::Crypto(format!("ec115 AES-CBC decrypt failed: {e}")))?;

        if lz4_block.len() < 2 {
            return Err(HexError::Crypto(
                "invalid encrypted response: too short".into(),
            ));
        }

        let declared_len = (lz4_block[0] as usize) | ((lz4_block[1] as usize) << 8);
        if declared_len + 2 > lz4_block.len() {
            return Err(HexError::Crypto(format!(
                "invalid encrypted response: declared lz4 length {declared_len} exceeds body length {}",
                lz4_block.len() - 2
            )));
        }

        lz4_flex::block::decompress(&lz4_block[2..2 + declared_len], 0x4000)
            .map_err(|e| HexError::Crypto(format!("ec115 LZ4 decompress failed: {e}")))
    }

    /// Encode the `k_ec` query token with random masks, timestamp, and salted CRC32.
    pub fn encode_token(&self, timestamp: i64) -> String {
        let mut rng = rand::thread_rng();
        let r1: u8 = rng.r#gen();
        let r2: u8 = rng.r#gen();
        self.encode_token_with_masks(timestamp, r1, r2)
    }

    pub fn encode_token_with_masks(&self, timestamp: i64, r1: u8, r2: u8) -> String {
        let mut tmp = Vec::with_capacity(48);
        let time_be = (timestamp as u32).to_be_bytes();

        for &b in &self.pub_key[..15] {
            tmp.push(b ^ r1);
        }
        tmp.push(r1);
        tmp.push(0x73 ^ r1);
        tmp.extend_from_slice(&[r1, r1, r1]);
        for i in 0..4 {
            tmp.push(r1 ^ time_be[3 - i]);
        }
        for &b in &self.pub_key[15..] {
            tmp.push(b ^ r2);
        }
        tmp.push(r2);
        tmp.push(0x01 ^ r2);
        tmp.extend_from_slice(&[r2, r2, r2]);

        let mut hasher = crc32fast::Hasher::new();
        hasher.update(CRC_SALT);
        hasher.update(&tmp);
        let crc_be = hasher.finalize().to_be_bytes();
        for i in 0..4 {
            tmp.push(crc_be[3 - i]);
        }

        STANDARD.encode(&tmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecdh_initializes_and_roundtrips_aes_lz4() {
        let cipher = EcdhCipher::new().unwrap();
        let token = cipher.encode_token(1_700_000_000);
        assert_eq!(STANDARD.decode(&token).unwrap().len(), 48);

        let plain = br#"{"status":2,"pickcode":"abc123"}"#;
        let compressed = lz4_flex::block::compress(plain);
        let mut framed = Vec::with_capacity(2 + compressed.len());
        framed.push((compressed.len() & 0xff) as u8);
        framed.push(((compressed.len() >> 8) & 0xff) as u8);
        framed.extend_from_slice(&compressed);

        let encrypted = cipher.encrypt(&framed).unwrap();
        let decrypted = cipher.decrypt(&encrypted).unwrap();
        assert_eq!(decrypted, plain);
    }

    #[test]
    fn matches_go_ec115_encrypt_decrypt_and_token_bit_for_bit() {
        // Golden vectors generated directly by Go `ec115.EcdhCipher`
        let key: [u8; 16] = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed,
            0xfe, 0x0f,
        ];
        let iv: [u8; 16] = [
            0xf0, 0xe1, 0xd2, 0xc3, 0xb4, 0xa5, 0x96, 0x87, 0x78, 0x69, 0x5a, 0x4b, 0x3c, 0x2d,
            0x1e, 0x0f,
        ];
        let mut pub_key = [0u8; 30];
        pub_key[0] = 29;
        pub_key[1] = 0x02;
        for (i, b) in pub_key.iter_mut().enumerate().skip(2) {
            *b = (i * 7) as u8;
        }
        let cipher = EcdhCipher::from_parts(key, iv, pub_key);

        let plain = b"appid=0&appversion=25.2.0&filename=test.mkv&filesize=1048576";
        let ct = cipher.encrypt(plain).unwrap();
        assert_eq!(
            hex::encode(&ct),
            "a11af920269326fb78643aa1fb809e1c9864484b14cf4dfaf493ff9f0492c13651da0f69b464ba289e599bb4941661977d6a98d55ac3870208c04c8443873e7d"
        );

        let go_resp_ct = hex::decode("8249472eb554a3a66b5b95f520422c2fc7964ef326a85398480bfb657b361d3857b1a6525e16fb8f0e5d6a4960403f9cafcae74494ab34c05cb80d5c93849357de352b51f234ecd4025eaa4b9573c12a").unwrap();
        let dec = cipher.decrypt(&go_resp_ct).unwrap();
        assert_eq!(
            dec,
            br#"{"status":2,"pickcode":"a1234567890abcd","sign_key":"","sign_check":""}"#
        );

        let tok = cipher.encode_token_with_masks(1_700_000_123, 15, 4);
        assert_eq!(
            tok,
            "Eg0BGhMsJT43MElCW1RtD3wPDw90/lxqbXRzeoGIl56lrKuyucDPBAUEBAQa7ym/"
        );
    }
}
