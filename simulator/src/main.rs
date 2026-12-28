use std::error::Error;
use std::net::Ipv4Addr;

use tapo_simulator::{Login, Model, Options, Simulator};

const USAGE: &str = "Usage: tapo-simulator <model>[:klap]@<address> ...
The account is tapo@example.com with the password simulator. Port 80 needs the right to bind a low port.
Models:";

fn main() -> Result<(), Box<dyn Error>> {
    let wanted: Vec<String> = std::env::args().skip(1).collect();
    let devices = wanted.iter().enumerate().map(|(index, text)| device(text, index)).collect::<Option<Vec<_>>>();
    let Some(devices) = devices.filter(|devices| !devices.is_empty()) else {
        let models: Vec<&str> = Model::ALL.iter().map(|model| model.name()).collect();
        println!("{USAGE} {}", models.join(", "));
        return Ok(());
    };
    let mut running = Vec::new();
    for options in devices {
        println!("{} at {}", options.model.name(), options.address);
        running.push(Simulator::start(options)?);
    }
    loop {
        std::thread::park();
    }
}

fn device(text: &str, index: usize) -> Option<Options> {
    let (name, address) = text.split_once('@')?;
    let (name, login) = name.strip_suffix(":klap").map_or((name, Login::Tpap), |name| (name, Login::Klap));
    let model = Model::ALL.into_iter().find(|model| model.name().eq_ignore_ascii_case(name))?;
    let address: Ipv4Addr = address.parse().ok()?;
    Some(Options {
        model,
        login,
        username: "tapo@example.com".to_owned(),
        password: "simulator".to_owned(),
        nickname: format!("Simulated {}", model.name()),
        mac: format!("5C-62-8B-00-00-{:02X}", index + 1),
        address,
        port: 80,
        answers_discovery: true,
    })
}
