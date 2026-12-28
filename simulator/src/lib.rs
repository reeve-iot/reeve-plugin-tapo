mod device;
mod face;
mod http;
mod login;

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use tokio::net::{TcpListener, UdpSocket};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use device::Device;
pub use device::Login;
pub use face::{Face, Model, Obedience};
use login::{Klap, Tpap};

const DISCOVERY_PORT: u16 = 20002;
const HEADER_LENGTH: usize = 16;

pub struct Options {
    pub model: Model,
    pub login: Login,
    pub username: String,
    pub password: String,
    pub nickname: String,
    pub mac: String,
    pub address: Ipv4Addr,
    pub port: u16,
    pub answers_discovery: bool,
}

pub struct Simulator {
    options: Options,
    device: Arc<Device>,
    runtime: Option<Runtime>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Simulator {
    pub fn start(mut options: Options) -> std::io::Result<Simulator> {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let listener = runtime.block_on(TcpListener::bind((options.address, options.port)))?;
        options.port = listener.local_addr()?.port();
        let device = Arc::new(Device {
            login: options.login,
            port: options.port,
            face: Mutex::new(Face::new(options.model, &options.mac, &options.nickname)),
            is_locked: AtomicBool::new(false),
            forbids_klap: AtomicBool::new(false),
            drops_after_a_command: AtomicBool::new(false),
            ends_sessions_after_a_command: AtomicBool::new(false),
            refuses_proofs: AtomicBool::new(false),
            ends_every_session: AtomicBool::new(false),
            thinks_after_proofs: AtomicUsize::new(usize::MAX),
            proofs: AtomicUsize::new(0),
            attempts: AtomicUsize::new(0),
            queries: AtomicUsize::new(0),
            garbles_the_next_answer: AtomicBool::new(false),
            methods: Mutex::default(),
            klap: Klap::new(&options.username, &options.password),
            tpap: Tpap::new(&options.password),
        });
        let simulator = Simulator { options, device, runtime: Some(runtime), tasks: Mutex::default() };
        simulator.serve(listener)?;
        Ok(simulator)
    }

    pub fn power_off(&self) {
        let tasks = std::mem::take(&mut *lock(&self.tasks));
        for task in tasks {
            task.abort();
            let _ = self.runtime().block_on(task);
        }
        self.forget_sessions();
    }

    pub fn power_on(&self) -> std::io::Result<()> {
        self.serve(self.runtime().block_on(TcpListener::bind((self.options.address, self.options.port)))?)
    }

    pub fn address(&self) -> Ipv4Addr {
        self.options.address
    }

    pub fn port(&self) -> u16 {
        self.options.port
    }

    pub fn face(&self) -> MutexGuard<'_, Face> {
        lock(&self.device.face)
    }

    pub fn forget_sessions(&self) {
        self.device.forget_sessions();
    }

    pub fn lock_itself(&self, is_locked: bool) {
        self.device.is_locked.store(is_locked, Ordering::SeqCst);
    }

    pub fn forbid_klap(&self, is_forbidden: bool) {
        self.device.forbids_klap.store(is_forbidden, Ordering::SeqCst);
    }

    pub fn drop_the_connection_after_a_command(&self) {
        self.device.drops_after_a_command.store(true, Ordering::SeqCst);
    }

    pub fn end_sessions_after_a_command(&self) {
        self.device.ends_sessions_after_a_command.store(true, Ordering::SeqCst);
    }

    pub fn refuse_proofs(&self, is_refused: bool) {
        self.device.refuses_proofs.store(is_refused, Ordering::SeqCst);
    }

    pub fn end_every_session(&self) {
        self.device.ends_every_session.store(true, Ordering::SeqCst);
        self.forget_sessions();
    }

    pub fn think_about_proofs(&self) {
        self.think_about_proofs_after(0);
    }

    pub fn think_about_proofs_after(&self, count: usize) {
        self.device.thinks_after_proofs.store(self.proofs() + count, Ordering::SeqCst);
    }

    pub fn garble_the_next_answer(&self) {
        self.device.garbles_the_next_answer.store(true, Ordering::SeqCst);
    }

    pub fn proofs(&self) -> usize {
        self.device.proofs.load(Ordering::SeqCst)
    }

    pub fn login_attempts(&self) -> usize {
        self.device.attempts.load(Ordering::SeqCst)
    }

    pub fn most_logins_at_once(&self) -> usize {
        self.device.tpap.most_at_once()
    }

    pub fn refuse_commands_after(&self, count: usize) {
        self.face().obeys_only = Some(count);
    }

    pub fn queries(&self) -> usize {
        self.device.queries.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> Vec<String> {
        lock(&self.device.methods).clone()
    }

    fn serve(&self, listener: TcpListener) -> std::io::Result<()> {
        let mut tasks = vec![self.runtime().spawn(http::serve(listener, self.device.clone()))];
        if self.options.answers_discovery {
            let socket = self.runtime().block_on(UdpSocket::bind((self.options.address, DISCOVERY_PORT)))?;
            tasks.push(self.runtime().spawn(announce(socket, announcement(&self.options), self.device.clone())));
        }
        lock(&self.tasks).extend(tasks);
        Ok(())
    }

    fn runtime(&self) -> &Runtime {
        self.runtime.as_ref().expect("the runtime ends with the simulator")
    }
}

impl Drop for Simulator {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn announce(socket: UdpSocket, announcement: Vec<u8>, device: Arc<Device>) {
    let mut buffer = [0; 2048];
    while let Ok((size, from)) = socket.recv_from(&mut buffer).await {
        let Some((header, query)) = buffer[..size].split_at_checked(HEADER_LENGTH) else { continue };
        let query: Value = serde_json::from_slice(query).unwrap_or_default();
        if query["params"]["rsa_key"].is_string() {
            device.queries.fetch_add(1, Ordering::SeqCst);
            let _ = socket.send_to(&[header, &announcement].concat(), from).await;
        }
    }
}

fn announcement(options: &Options) -> Vec<u8> {
    let encrypt_type = match options.login {
        Login::Klap => "KLAP",
        Login::Tpap => "TPAP",
    };
    let mut result = json!({
        "device_id": "0123456789abcdef0123456789abcdef",
        "device_model": format!("{}(EU)", options.model.name()),
        "device_type": options.model.family(),
        "factory_default": false,
        "ip": options.address.to_string(),
        "mac": options.mac,
        "mgt_encrypt_schm": {
            "encrypt_type": encrypt_type, "http_port": options.port, "is_support_https": options.model == Model::Camera, "lv": 2,
        },
    });
    if options.login == Login::Tpap {
        result["tpap"] = json!({"dac": 0, "noc": 0, "pake": [2], "port": options.port, "tls": 0});
    }
    json!({"error_code": 0, "result": result}).to_string().into_bytes()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
