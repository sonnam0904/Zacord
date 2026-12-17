//! Backup key exchange + symmetric decryption primitives — port of `src/sync/crypto.ts`.
//!
//! Verified against the zalo-linux bundles:
//!   - RSA keywrap:   src/pc-dist/lazy/main-startup.*.js  (generateKeyPairSync + privateDecrypt)
//!   - AES params:    native db-cross-v4-native.node  (process_zdb4_v2, EVP_aes_256_cbc, padding off)
//!
//! The phone encrypts a symmetric "backup key" with the PC's ephemeral RSA public key. The PC
//! RSA-unwraps it, then the native layer derives the AES-256 key from that string and decrypts the
//! ZDB4.0 container in 64 KiB chunks with a zero IV and no padding.

use aes::Aes256;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use cbc::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use rsa::pkcs8::EncodePublicKey;
use rsa::traits::{PrivateKeyParts, PublicKeyParts};
use rsa::{BigUint, RsaPrivateKey, RsaPublicKey};

use crate::errors::{Error, Result};
use crate::sync::types::BackupFormat;

/// 64 KiB — the native layer decrypts the container in independent blocks.
const AES_CHUNK_SIZE: usize = 0x10000;

/// An ephemeral RSA-2048 session key pair used to receive the wrapped backup key.
pub struct BackupKeySession {
    pub private_key: RsaPrivateKey,
    pub public_key: RsaPublicKey,
    /// Base64 of the public key in SPKI DER form — sent to the phone in the sync trigger.
    pub public_key_base64: String,
}

impl BackupKeySession {
    /// Generate a fresh RSA-2048 session key pair (modulusLength 2048; public exported as SPKI DER).
    pub fn new() -> Result<Self> {
        let mut rng = rand::thread_rng();
        let private_key = RsaPrivateKey::new(&mut rng, 2048)
            .map_err(|e| Error::Crypto(format!("rsa keygen: {e}")))?;
        let public_key = RsaPublicKey::from(&private_key);
        let der = public_key
            .to_public_key_der()
            .map_err(|e| Error::Crypto(format!("spki der: {e}")))?;
        let public_key_base64 = B64.encode(der.as_bytes());
        Ok(Self { private_key, public_key, public_key_base64 })
    }

    /// RSA-unwrap the phone-supplied `encrypted_key` (base64) into the raw key string.
    ///
    /// The app passes `RSA_PKCS1_PADDING`, but OpenSSL 3 / Node 22+ refuse PKCS1 v1.5 for *private*
    /// decryption, so (like the TS port) we decrypt raw (`RSA_NO_PADDING`) and strip the PKCS#1 v1.5
    /// type-2 padding ourselves — byte-identical result. The plaintext is then read as `hex` for
    /// CrossV2 and `base64` for CrossV1 (`main-startup.*.js decrypt()`).
    pub fn decrypt_key(&self, encrypted_key_base64: &str, format: BackupFormat) -> Result<String> {
        let ct = B64
            .decode(encrypted_key_base64.as_bytes())
            .map_err(|e| Error::Crypto(format!("decrypt_key base64: {e}")))?;

        // Raw RSA: m = c^d mod n, then left-pad to the modulus size.
        let c = BigUint::from_bytes_be(&ct);
        let m = c.modpow(self.private_key.d(), self.private_key.n());
        let mut block = m.to_bytes_be();
        let k = self.private_key.size();
        if block.len() < k {
            let mut padded = vec![0u8; k - block.len()];
            padded.extend_from_slice(&block);
            block = padded;
        }

        let decrypted = unpad_pkcs1v15(&block)?;
        Ok(match format {
            BackupFormat::CrossV2 => hex::encode(decrypted),
            BackupFormat::CrossV1 => B64.encode(decrypted),
        })
    }
}

/// Strip PKCS#1 v1.5 type-2 (encryption) padding: `0x00 0x02 <PS, non-zero> 0x00 <message>`.
fn unpad_pkcs1v15(block: &[u8]) -> Result<Vec<u8>> {
    if block.len() < 11 || block[0] != 0x00 || block[1] != 0x02 {
        return Err(Error::Crypto("Invalid PKCS1 v1.5 padding (bad header)".into()));
    }
    let mut i = 2;
    while i < block.len() && block[i] != 0x00 {
        i += 1;
    }
    if i >= block.len() {
        return Err(Error::Crypto("Invalid PKCS1 v1.5 padding (no separator)".into()));
    }
    Ok(block[i + 1..].to_vec())
}

/// Build the raw 32-byte AES-256 key from the unwrapped key string.
///
/// Native `process_zdb4_v2`: take the first 32 chars of the key string, uppercase ASCII a-z, use
/// the bytes DIRECTLY as the key (zero-padded if shorter). NOT hashed, NOT hex-decoded.
pub fn derive_aes_key(key_string: &str) -> [u8; 32] {
    let mut key = [0u8; 32];
    let upper = key_string.to_uppercase();
    for (i, ch) in upper.chars().take(32).enumerate() {
        // Mirror JS `charCodeAt(i) & 0xff` (UTF-16 code unit low byte).
        key[i] = (ch as u32 & 0xff) as u8;
    }
    key
}

/// AES-256-CBC decrypt the way the native layer does: zero IV, no padding, processed in independent
/// 64 KiB chunks (the IV is reset to zero per chunk, never chained).
///
/// This decrypts the raw AES layer only; the plaintext is still a ZDB4.0 container that must be
/// xz-decompressed into sqlite file(s) — see [`crate::sync::zdb4`].
pub fn aes_decrypt_no_pad(ciphertext: &[u8], aes_key: &[u8; 32]) -> Result<Vec<u8>> {
    if ciphertext.len() % 16 != 0 {
        return Err(Error::Crypto("Ciphertext length not AES block".into()));
    }
    let iv = [0u8; 16];
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks(AES_CHUNK_SIZE) {
        let mut buf = chunk.to_vec();
        let dec = cbc::Decryptor::<Aes256>::new_from_slices(aes_key, &iv)
            .map_err(|e| Error::Crypto(format!("aes dec init: {e}")))?;
        let pt = dec
            .decrypt_padded_mut::<NoPadding>(&mut buf)
            .map_err(|e| Error::Crypto(format!("aes dec no-pad: {e}")))?;
        out.extend_from_slice(pt);
    }
    Ok(out)
}
