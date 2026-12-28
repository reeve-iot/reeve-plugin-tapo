// Adapted from the tests of the crate tapo 0.13.0, Copyright (c) 2022-2025 Mihai Dinculescu, under the MIT licence.
// See THIRD-PARTY-NOTICES.md.

use std::collections::HashMap;
use std::sync::Mutex;

use rand::RngExt as _;
use serde_json::Value;

use super::crypto;
use super::klap_cipher::Cipher;
use crate::lock;

pub struct Klap {
    auth_hash: [u8; 32],
    sessions: Mutex<HashMap<String, Session>>,
}

struct Session {
    local_seed: Vec<u8>,
    remote_seed: [u8; 16],
    cipher: Cipher,
    next_seq: i32,
    confirmed: bool,
}

impl Klap {
    pub fn new(username: &str, password: &str) -> Klap {
        let account = [crypto::sha1(username.as_bytes()), crypto::sha1(password.as_bytes())].concat();
        Klap { auth_hash: crypto::sha256(&account), sessions: Mutex::default() }
    }

    pub fn forget_sessions(&self) {
        lock(&self.sessions).clear();
    }

    pub fn handshake1(&self, local_seed: &[u8]) -> (String, Vec<u8>) {
        let remote_seed: [u8; 16] = rand::rng().random();
        let proof = crypto::sha256(&[local_seed, &remote_seed, &self.auth_hash].concat());
        let cookie = base16ct::upper::encode_string(&rand::rng().random::<[u8; 16]>());
        let cipher = Cipher::new(local_seed, &remote_seed, &self.auth_hash);
        let next_seq = cipher.start_seq().wrapping_add(1);
        let session = Session { local_seed: local_seed.to_vec(), remote_seed, cipher, next_seq, confirmed: false };
        lock(&self.sessions).insert(cookie.clone(), session);
        (cookie, [remote_seed.as_slice(), &proof].concat())
    }

    pub fn handshake2(&self, cookie: &str, proof: &[u8]) -> bool {
        let mut sessions = lock(&self.sessions);
        let Some(session) = sessions.get_mut(cookie) else { return false };
        let expected = crypto::sha256(&[session.remote_seed.as_slice(), &session.local_seed, &self.auth_hash].concat());
        session.confirmed = expected == proof;
        session.confirmed
    }

    pub fn answer(&self, cookie: &str, seq: i32, body: &[u8], handle: impl FnOnce(Value) -> Value) -> Option<Vec<u8>> {
        let mut sessions = lock(&self.sessions);
        let session = sessions.get_mut(cookie).filter(|session| session.confirmed && session.next_seq == seq)?;
        let request = serde_json::from_str(&session.cipher.decrypt(seq, body)?).ok()?;
        session.next_seq = seq.wrapping_add(1);
        Some(session.cipher.encrypt(seq, &handle(request).to_string()))
    }
}
