// From the tests of the crate tapo 0.13.0, Copyright (c) 2022-2025 Mihai Dinculescu, under the MIT licence.
// See THIRD-PARTY-NOTICES.md.

use aes::Aes128;
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};

use super::crypto;

pub struct Cipher {
    key: [u8; 16],
    iv: [u8; 12],
    start_seq: i32,
    signing_key: [u8; 28],
}

impl Cipher {
    pub fn new(local_seed: &[u8], remote_seed: &[u8], auth_hash: &[u8]) -> Self {
        let derive = |label: &[u8]| crypto::sha256(&[label, local_seed, remote_seed, auth_hash].concat());
        let iv_hash = derive(b"iv");

        Self {
            key: derive(b"lsk")[..16].try_into().expect("16 bytes"),
            iv: iv_hash[..12].try_into().expect("12 bytes"),
            start_seq: i32::from_be_bytes(iv_hash[28..].try_into().expect("4 bytes")),
            signing_key: derive(b"ldk")[..28].try_into().expect("28 bytes"),
        }
    }

    pub fn start_seq(&self) -> i32 {
        self.start_seq
    }

    pub fn decrypt(&self, seq: i32, body: &[u8]) -> Option<String> {
        let (signature, ciphertext) = body.split_at_checked(32)?;
        if self.sign(seq, ciphertext) != signature {
            return None;
        }

        let plaintext =
            cbc::Decryptor::<Aes128>::new(&self.key.into(), &self.iv(seq).into()).decrypt_padded_vec::<Pkcs7>(ciphertext).ok()?;

        String::from_utf8(plaintext).ok()
    }

    pub fn encrypt(&self, seq: i32, plaintext: &str) -> Vec<u8> {
        let ciphertext = cbc::Encryptor::<Aes128>::new(&self.key.into(), &self.iv(seq).into())
            .encrypt_padded_vec::<Pkcs7>(plaintext.as_bytes());

        [&self.sign(seq, &ciphertext), ciphertext.as_slice()].concat()
    }

    fn sign(&self, seq: i32, ciphertext: &[u8]) -> [u8; 32] {
        crypto::sha256(&[&self.signing_key, seq.to_be_bytes().as_slice(), ciphertext].concat())
    }

    fn iv(&self, seq: i32) -> [u8; 16] {
        let mut iv = [0u8; 16];
        iv[..12].copy_from_slice(&self.iv);
        iv[12..].copy_from_slice(&seq.to_be_bytes());
        iv
    }
}
