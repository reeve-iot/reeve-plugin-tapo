use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::holds::Permit;

const MOST_EXCHANGES: usize = 8;
const LONGEST_HEAD: usize = 16 * 1024;
const LONGEST_REQUEST: usize = 256 * 1024;
const LONGEST_ANSWER: u64 = 1024 * 1024;
const LONGEST_WAIT_FOR_A_REQUEST: Duration = Duration::from_secs(3);
const LONGEST_EXCHANGE: Duration = Duration::from_secs(20);
const LONGEST_REGISTRATION: u64 = 64 * 1024;
const MOST_ROUNDS: f64 = 100_000.0;
const HEAD_END: &[u8] = b"\r\n\r\n";
const REGISTRATION: &[u8] = b"pake_register";
const PROOFS: [&[u8]; 2] = [b"/app/handshake2", b"pake_share"];

pub struct Gate {
    port: u16,
    notes: Arc<Notes>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct Notes {
    has_sent_a_proof: AtomicBool,
    has_lost_an_answer_to_a_proof: AtomicBool,
    last_fault: AtomicU8,
    forwarded: AtomicUsize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    NoAnswer = 1,
    UnusableAnswer = 2,
    NoPermit = 3,
}

impl Gate {
    pub async fn open(device: SocketAddrV4, permit: Permit) -> io::Result<Gate> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let notes = Arc::new(Notes::default());
        let task = tokio::spawn(serve(listener, device, permit, notes.clone()));
        Ok(Gate { port, notes, task })
    }

    pub fn address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port)
    }

    pub fn expect_a_login(&self) {
        self.notes.has_sent_a_proof.store(false, Ordering::SeqCst);
        self.notes.has_lost_an_answer_to_a_proof.store(false, Ordering::SeqCst);
        self.notes.last_fault.store(0, Ordering::SeqCst);
    }

    pub fn has_sent_a_proof(&self) -> bool {
        self.notes.has_sent_a_proof.load(Ordering::SeqCst)
    }

    pub fn has_lost_an_answer_to_a_proof(&self) -> bool {
        self.notes.has_lost_an_answer_to_a_proof.load(Ordering::SeqCst)
    }

    pub fn forwarded(&self) -> usize {
        self.notes.forwarded.load(Ordering::SeqCst)
    }

    pub fn last_fault(&self) -> Option<Fault> {
        match self.notes.last_fault.load(Ordering::SeqCst) {
            1 => Some(Fault::NoAnswer),
            2 => Some(Fault::UnusableAnswer),
            3 => Some(Fault::NoPermit),
            _ => None,
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(listener: TcpListener, device: SocketAddrV4, permit: Permit, notes: Arc<Notes>) {
    let permit = Arc::new(permit);
    admit(listener, |mut client| {
        let (permit, notes) = (permit.clone(), notes.clone());
        async move {
            let Some(request) = take_request(&mut client).await else { return };
            notes.last_fault.store(0, Ordering::SeqCst);
            let exchange = async { exchange(request?, &mut client, device, &permit, &notes).await };
            let fault = match timeout(LONGEST_EXCHANGE, exchange).await {
                Ok(Ok(())) => return,
                Ok(Err(error)) if error.kind() == ErrorKind::PermissionDenied => Fault::NoPermit,
                Ok(Err(error)) if error.kind() == ErrorKind::InvalidData => Fault::UnusableAnswer,
                _ => Fault::NoAnswer,
            };
            notes.last_fault.store(fault as u8, Ordering::SeqCst);
        }
    })
    .await;
}

async fn admit<Work: Future<Output = ()> + Send + 'static>(listener: TcpListener, work: impl Fn(TcpStream) -> Work) {
    let mut exchanges = JoinSet::new();
    while let Ok((client, _)) = listener.accept().await {
        while exchanges.try_join_next().is_some() {}
        if exchanges.len() < MOST_EXCHANGES {
            exchanges.spawn(work(client));
        }
    }
}

async fn take_request(client: &mut TcpStream) -> Option<io::Result<(String, Vec<u8>)>> {
    timeout(LONGEST_WAIT_FOR_A_REQUEST, read_request(client)).await.ok()
}

async fn read_request(client: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let (head, mut body) = read_head(client).await?;
    if !head.starts_with("POST ") {
        return Err(ErrorKind::InvalidData.into());
    }
    let length = content_length(&head)?.unwrap_or(0);
    if length > LONGEST_REQUEST {
        return Err(ErrorKind::InvalidData.into());
    }
    let missing = length.saturating_sub(body.len());
    let read = body.len();
    body.resize(read + missing, 0);
    client.read_exact(&mut body[read..]).await?;
    Ok((head, body))
}

async fn exchange(
    (head, body): (String, Vec<u8>),
    client: &mut TcpStream,
    address: SocketAddrV4,
    permit: &Permit,
    notes: &Notes,
) -> io::Result<()> {
    let request = [without(&head, "host").as_bytes(), format!("Host: {address}").as_bytes(), HEAD_END, &body].concat();

    let mut device = TcpStream::connect(address).await?;
    if PROOFS.iter().any(|proof| contains(&request, proof)) {
        if !permit.is_given().await {
            return Err(ErrorKind::PermissionDenied.into());
        }
        notes.has_sent_a_proof.store(true, Ordering::SeqCst);
        notes.has_lost_an_answer_to_a_proof.store(true, Ordering::SeqCst);
    }
    notes.forwarded.fetch_add(1, Ordering::SeqCst);
    device.write_all(&request).await?;
    let (head, body) = read_head(&mut device).await?;
    notes.has_lost_an_answer_to_a_proof.store(false, Ordering::SeqCst);
    if !is_final(&head) {
        return Err(ErrorKind::InvalidData.into());
    }
    if contains(&request, REGISTRATION) {
        let answer = registration(&head, body, device).await?;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", answer.len());
        client.write_all(head.as_bytes()).await?;
        return client.write_all(answer.as_bytes()).await;
    }
    client.write_all(without(&head, "connection").as_bytes()).await?;
    client.write_all(b"Connection: close\r\n\r\n").await?;
    let length = content_length(&head)?.map_or(u64::MAX, |length| length as u64);
    let mut answer = body.as_slice().chain(device).take(length.min(LONGEST_ANSWER));
    let (mut from_client, mut to_client) = client.split();
    tokio::select! {
        copied = tokio::io::copy(&mut answer, &mut to_client) => match copied? {
            LONGEST_ANSWER if length > LONGEST_ANSWER => Err(ErrorKind::InvalidData.into()),
            _ => Ok(()),
        },
        _ = from_client.read_u8() => Ok(()),
    }
}

async fn registration(head: &str, body: Vec<u8>, device: TcpStream) -> io::Result<String> {
    let length = content_length(head)?.map(|length| length as u64).filter(|length| *length <= LONGEST_REGISTRATION);
    let length = length.ok_or(ErrorKind::InvalidData)?;
    let mut answer = Vec::new();
    body.as_slice().chain(device).take(length).read_to_end(&mut answer).await?;
    let answer: Value = serde_json::from_slice(&answer).map_err(|_| ErrorKind::InvalidData)?;
    if asks_for_too_much_work(&answer) { Err(ErrorKind::InvalidData.into()) } else { Ok(answer.to_string()) }
}

fn asks_for_too_much_work(answer: &Value) -> bool {
    match answer {
        Value::Number(number) => number.as_f64().is_none_or(|number| number > MOST_ROUNDS),
        Value::Array(parts) => parts.iter().any(asks_for_too_much_work),
        Value::Object(parts) => parts.values().any(asks_for_too_much_work),
        Value::String(text) => text.contains("rounds=") || text.parse().is_ok_and(|number: f64| number > MOST_ROUNDS),
        Value::Null | Value::Bool(_) => false,
    }
}

fn contains(bytes: &[u8], wanted: &[u8]) -> bool {
    bytes.windows(wanted.len()).any(|part| part == wanted)
}

async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let mut part = [0; 4096];
    loop {
        let size = stream.read(&mut part).await?;
        let searched = bytes.len().saturating_sub(HEAD_END.len());
        bytes.extend_from_slice(&part[..size]);
        if let Some(end) = bytes[searched..].windows(HEAD_END.len()).position(|part| part == HEAD_END) {
            let body = bytes.split_off(searched + end + HEAD_END.len());
            let head = String::from_utf8(bytes).map_err(|_| ErrorKind::InvalidData)?;
            return Ok((head, body));
        }
        if size == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        if bytes.len() > LONGEST_HEAD || !bytes[0].is_ascii_uppercase() {
            return Err(ErrorKind::InvalidData.into());
        }
    }
}

fn content_length(head: &str) -> io::Result<Option<usize>> {
    let mut lengths = head.lines().filter(|line| is_header(line, "content-length"));
    let Some(line) = lengths.next() else { return Ok(None) };
    let length = line.split_once(':').and_then(|(_, length)| length.trim().parse().ok());
    match (length, lengths.next()) {
        (Some(length), None) => Ok(Some(length)),
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

fn without(head: &str, name: &str) -> String {
    head.lines().filter(|line| !line.is_empty() && !is_header(line, name)).flat_map(|line| [line, "\r\n"]).collect()
}

fn is_header(line: &str, name: &str) -> bool {
    line.split_once(':').is_some_and(|(header, _)| header.trim().eq_ignore_ascii_case(name))
}

fn is_final(head: &str) -> bool {
    let status = head.split_ascii_whitespace().nth(1).and_then(|status| status.parse::<u16>().ok());
    status.is_some_and(|status| (200..300).contains(&status) || (400..600).contains(&status))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_registration_may_ask_for_bounded_work_only() {
        let shadow = |salt: &str, rounds: Value| {
            let params = json!({"passwd_id": 5, "passwd_salt": salt, "passwd_rounds": rounds});
            json!({"result": {"iterations": 5000, "extra_crypt": {"type": "password_shadow", "params": params}}})
        };
        assert!(!asks_for_too_much_work(&shadow("$5$abcdefgh$", json!(5000))));
        for refused in [
            shadow("$5$abcdefgh$", json!(999_999_999)),
            shadow("$5$abcdefgh$", json!("999999999")),
            shadow("$5$rounds=999999999$abcdefgh$", json!(5000)),
            json!({"result": {"iterations": 4_000_000_000_u64}}),
        ] {
            assert!(asks_for_too_much_work(&refused), "{refused}");
        }
    }
    #[test]
    fn an_answer_has_one_length() {
        assert_eq!(content_length("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n").unwrap(), Some(2));
        assert!(content_length("HTTP/1.1 200 OK\r\nContent-Length: 2\r\ncontent-length: 40\r\n").is_err());
    }

    #[tokio::test]
    async fn only_a_few_connections_are_open_at_once() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let _serving = tokio::spawn(admit(listener, |mut client| async move {
            client.write_all(b"in").await.unwrap();
            let _ = client.read_u8().await;
        }));

        let mut admitted = Vec::new();
        for _ in 0..MOST_EXCHANGES {
            let mut client = TcpStream::connect(address).await.unwrap();
            client.read_exact(&mut [0; 2]).await.unwrap();
            admitted.push(client);
        }
        let mut one_more = TcpStream::connect(address).await.unwrap();
        let size = timeout(Duration::from_secs(10), one_more.read(&mut [0; 2])).await.expect("the gate closes it");
        assert_eq!(size.unwrap_or_default(), 0);
    }
    #[tokio::test]
    async fn half_a_request_does_not_hold_its_place_for_long() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).await.unwrap();
        client.write_all(b"POST /app HTTP/1.1\r\nContent-Length: 9\r\n\r\nhalf").await.unwrap();

        let (mut accepted, _) = listener.accept().await.unwrap();
        let request = timeout(Duration::from_secs(10), take_request(&mut accepted)).await.expect("the wait ends");
        assert!(request.is_none());
    }
}
