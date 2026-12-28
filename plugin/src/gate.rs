use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

const LONGEST_HEAD: usize = 16 * 1024;
const LONGEST_REQUEST: usize = 256 * 1024;
const LONGEST_ANSWER: u64 = 1024 * 1024;
const LONGEST_EXCHANGE: Duration = Duration::from_secs(20);
const HEAD_END: &[u8] = b"\r\n\r\n";
const PROOFS: [&[u8]; 2] = [b"/app/handshake2", b"pake_share"];

pub struct Gate {
    port: u16,
    has_sent_a_proof: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Gate {
    pub async fn open(device: SocketAddrV4) -> io::Result<Gate> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let has_sent_a_proof = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(serve(listener, device, has_sent_a_proof.clone()));
        Ok(Gate { port, has_sent_a_proof, task })
    }

    pub fn address(&self) -> SocketAddrV4 {
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port)
    }

    pub fn expect_a_login(&self) {
        self.has_sent_a_proof.store(false, Ordering::SeqCst);
    }

    pub fn has_sent_a_proof(&self) -> bool {
        self.has_sent_a_proof.load(Ordering::SeqCst)
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(listener: TcpListener, device: SocketAddrV4, has_sent_a_proof: Arc<AtomicBool>) {
    let mut exchanges = JoinSet::new();
    while let Ok((client, _)) = listener.accept().await {
        while exchanges.try_join_next().is_some() {}
        let has_sent_a_proof = has_sent_a_proof.clone();
        exchanges.spawn(async move { timeout(LONGEST_EXCHANGE, exchange(client, device, &has_sent_a_proof)).await });
    }
}

async fn exchange(mut client: TcpStream, address: SocketAddrV4, has_sent_a_proof: &AtomicBool) -> io::Result<()> {
    let (head, mut body) = read_head(&mut client).await?;
    if !head.starts_with("POST ") {
        return Err(ErrorKind::InvalidData.into());
    }
    let length = content_length(&head).unwrap_or(0);
    if length > LONGEST_REQUEST {
        return Err(ErrorKind::InvalidData.into());
    }
    let missing = length.saturating_sub(body.len());
    let read = body.len();
    body.resize(read + missing, 0);
    client.read_exact(&mut body[read..]).await?;
    let request = [without(&head, "host").as_bytes(), format!("Host: {address}").as_bytes(), HEAD_END, &body].concat();

    let mut device = TcpStream::connect(address).await?;
    if PROOFS.iter().any(|proof| request.windows(proof.len()).any(|part| part == *proof)) {
        has_sent_a_proof.store(true, Ordering::SeqCst);
    }
    device.write_all(&request).await?;
    let (head, body) = read_head(&mut device).await?;
    if !is_final(&head) {
        return Err(ErrorKind::InvalidData.into());
    }
    client.write_all(without(&head, "connection").as_bytes()).await?;
    client.write_all(b"Connection: close\r\n\r\n").await?;
    let length = content_length(&head).map_or(LONGEST_ANSWER, |length| LONGEST_ANSWER.min(length as u64));
    let mut answer = body.as_slice().chain(device).take(length);
    let (mut from_client, mut to_client) = client.split();
    tokio::select! {
        copied = tokio::io::copy(&mut answer, &mut to_client) => copied.map(drop),
        _ = from_client.read_u8() => Ok(()),
    }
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
        if size == 0 || bytes.len() > LONGEST_HEAD || !bytes[0].is_ascii_uppercase() {
            return Err(ErrorKind::InvalidData.into());
        }
    }
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| is_header(line, "content-length").then(|| line.split_once(':')?.1.trim().parse().ok())?)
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
