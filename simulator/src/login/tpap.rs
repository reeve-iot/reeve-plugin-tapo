// Adapted from the tests of the crate tapo 0.13.0, Copyright (c) 2022-2025 Mihai Dinculescu, under the MIT licence.
// See THIRD-PARTY-NOTICES.md.

use std::collections::HashMap;
use std::sync::Mutex;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use rand::RngExt as _;
use serde_json::{Value, json};

use super::crypto;
use super::spake2p::Verifier;
use super::tpap_cipher::Cipher;
use crate::lock;

const WRONG_PASSWORD: i64 = -2203;
const LOCKED: i64 = -2101;
const PARAMS: i64 = -1008;
const ITERATIONS: u32 = 3000;

pub struct Tpap {
    credential: String,
    salt: [u8; 16],
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    pending: Option<Verifier>,
    most_at_once: usize,
    sessions: HashMap<String, Session>,
}

struct Session {
    cipher: Cipher,
    next_seq: i32,
}

pub enum Step {
    Discovered,
    Registered,
    LoggedIn,
    Refused,
}

impl Tpap {
    pub fn new(password: &str) -> Tpap {
        Tpap { credential: crypto::sha1_hex(password.as_bytes()), salt: rand::rng().random(), state: Mutex::default() }
    }

    pub fn forget_sessions(&self) {
        let mut state = lock(&self.state);
        state.sessions.clear();
        state.pending = None;
    }

    pub fn most_at_once(&self) -> usize {
        lock(&self.state).most_at_once
    }

    pub fn login(&self, body: &[u8], port: u16, is_locked: bool) -> (Step, Value) {
        let request: Value = serde_json::from_slice(body).unwrap_or_default();
        let params = &request["params"];
        match params["sub_method"].as_str() {
            Some("discover") => {
                let tpap = json!({"tls": 0, "dac": 0, "noc": 0, "pake": [2], "port": port});
                (Step::Discovered, json!({"error_code": 0, "result": {"sub_method": "discover", "tpap": tpap}}))
            }
            Some("pake_register") if is_locked => (Step::Refused, json!({"error_code": LOCKED})),
            Some("pake_register") => match self.register(params) {
                Some(result) => (Step::Registered, json!({"error_code": 0, "result": result})),
                None => (Step::Refused, json!({"error_code": PARAMS})),
            },
            Some("pake_share") => match self.share(params) {
                Some(result) => (Step::LoggedIn, json!({"error_code": 0, "result": result})),
                None => (Step::Refused, json!({"error_code": WRONG_PASSWORD})),
            },
            _ => (Step::Refused, json!({"error_code": PARAMS})),
        }
    }

    pub fn answer(&self, token: &str, body: &[u8], handle: impl FnOnce(Value) -> Value) -> Option<Vec<u8>> {
        let mut state = lock(&self.state);
        let session = state.sessions.get_mut(token)?;
        let (seq, request) = session.cipher.decrypt(body)?;
        if seq != session.next_seq {
            return None;
        }
        session.next_seq = seq.wrapping_add(1);
        let request = serde_json::from_str(&request).ok()?;
        Some(session.cipher.encrypt(seq, &handle(request).to_string()))
    }

    fn register(&self, params: &Value) -> Option<Value> {
        let is_admin = params["username"] == crypto::md5_hex(b"admin").as_str();
        if !is_admin || params["passcode_type"] != "userpw" {
            return None;
        }
        let user_random = decode(&params["user_random"])?;
        let device_random: [u8; 32] = rand::rng().random();
        let verifier = Verifier::new(&self.credential, &self.salt, ITERATIONS, &user_random, &device_random);
        let result = json!({
            "sub_method": "pake_register",
            "extra_crypt": {"type": "password_shadow", "params": {"passwd_id": 2}},
            "encryption": "aes_128_ccm",
            "cipher_suites": 1,
            "iterations": ITERATIONS,
            "dev_random": STANDARD.encode(device_random),
            "dev_salt": STANDARD.encode(self.salt),
            "dev_share": STANDARD.encode(verifier.share()),
        });
        let mut state = lock(&self.state);
        state.most_at_once = state.most_at_once.max(if state.pending.is_some() { 2 } else { 1 });
        state.pending = Some(verifier);
        Some(result)
    }

    fn share(&self, params: &Value) -> Option<Value> {
        let mut state = lock(&self.state);
        let verifier = state.pending.take()?;
        let (confirm, shared_key) = verifier.confirm(&decode(&params["user_share"])?, &decode(&params["user_confirm"])?)?;
        let token = base16ct::lower::encode_string(&rand::rng().random::<[u8; 16]>());
        let start_seq: i32 = rand::rng().random();
        state.sessions.insert(token.clone(), Session { cipher: Cipher::new(&shared_key), next_seq: start_seq });
        Some(json!({"dev_confirm": STANDARD.encode(confirm), "stok": token, "start_seq": start_seq, "expired": 604_800}))
    }
}

fn decode(text: &Value) -> Option<Vec<u8>> {
    STANDARD.decode(text.as_str()?).ok()
}
