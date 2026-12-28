use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde_json::{Value, json};

use crate::face::Face;
use crate::lock;
use crate::login::{Klap, Step, Tpap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    Klap,
    Tpap,
}

pub struct Device {
    pub login: Login,
    pub port: u16,
    pub face: Mutex<Face>,
    pub is_locked: AtomicBool,
    pub forbids_klap: AtomicBool,
    pub drops_after_a_command: AtomicBool,
    pub ends_sessions_after_a_command: AtomicBool,
    pub refuses_proofs: AtomicBool,
    pub ends_every_session: AtomicBool,
    pub thinks_after_proofs: AtomicUsize,
    pub proofs: AtomicUsize,
    pub attempts: AtomicUsize,
    pub queries: AtomicUsize,
    pub garbles_the_next_answer: AtomicBool,
    pub methods: Mutex<Vec<String>>,
    pub klap: Klap,
    pub tpap: Tpap,
}

impl Device {
    pub fn login(&self, body: &[u8]) -> Option<Vec<u8>> {
        if self.login == Login::Klap {
            return Some(json!({"error_code": -1003}).to_string().into_bytes());
        }
        if self.refuses_proofs.load(Ordering::SeqCst) && String::from_utf8_lossy(body).contains("pake_share") {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            return Some(json!({"error_code": -7777}).to_string().into_bytes());
        }
        let (step, answer) = self.tpap.login(body, self.port, self.is_locked.load(Ordering::SeqCst));
        if matches!(step, Step::LoggedIn | Step::Refused) {
            self.attempts.fetch_add(1, Ordering::SeqCst);
        }
        Some(answer.to_string().into_bytes())
    }

    pub fn handshake1(&self, seed: &[u8]) -> Option<(String, Vec<u8>)> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let is_open = self.login == Login::Klap && !self.forbids_klap.load(Ordering::SeqCst);
        is_open.then(|| self.klap.handshake1(seed))
    }

    pub fn handshake2(&self, cookie: &str, proof: &[u8]) -> bool {
        !self.refuses_proofs.load(Ordering::SeqCst) && self.klap.handshake2(cookie, proof)
    }

    pub async fn think_about(&self, path: &str, body: &[u8]) {
        let is_a_proof = path == "/app/handshake2" || String::from_utf8_lossy(body).contains("pake_share");
        if is_a_proof && self.proofs.fetch_add(1, Ordering::SeqCst) >= self.thinks_after_proofs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }

    pub fn klap_request(&self, cookie: &str, seq: i32, body: &[u8]) -> Option<Option<Vec<u8>>> {
        if self.ends_every_session.load(Ordering::SeqCst) {
            return None;
        }
        let mut is_dropped = false;
        let commands = self.commands();
        let answer = self.klap.answer(cookie, seq, body, |request| self.handle(&request, &mut is_dropped))?;
        Some(self.end_sessions_after((!is_dropped).then_some(answer), commands))
    }

    pub fn tpap_request(&self, token: &str, body: &[u8]) -> Option<Option<Vec<u8>>> {
        if self.ends_every_session.load(Ordering::SeqCst) {
            return None;
        }
        if self.garbles_the_next_answer.swap(false, Ordering::SeqCst) {
            return Some(Some(vec![0x5A; 64]));
        }
        let mut is_dropped = false;
        let commands = self.commands();
        let answer = self.tpap.answer(token, body, |request| self.handle(&request, &mut is_dropped))?;
        Some(self.end_sessions_after((!is_dropped).then_some(answer), commands))
    }

    pub fn forget_sessions(&self) {
        self.klap.forget_sessions();
        self.tpap.forget_sessions();
    }

    fn end_sessions_after(&self, body: Option<Vec<u8>>, commands: usize) -> Option<Vec<u8>> {
        if self.ends_sessions_after_a_command.load(Ordering::SeqCst) && self.commands() > commands {
            self.forget_sessions();
        }
        body
    }

    fn commands(&self) -> usize {
        lock(&self.methods).iter().filter(|method| method.contains("set_device_info")).count()
    }

    fn handle(&self, request: &Value, is_dropped: &mut bool) -> Value {
        let text = request.to_string();
        *is_dropped = text.contains("set_device_info") && self.drops_after_a_command.load(Ordering::SeqCst);
        lock(&self.methods).push(text);
        lock(&self.face).answer(request)
    }
}
