#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::process::ExitCode;

use reeve_plugin::records::{HealthReport, PluginHealthStatus};
use reeve_plugin::{Host, Plugin, PluginType, Result, plugin};

struct Tapo;

fn main() -> ExitCode {
    tapo().run()
}

fn tapo() -> PluginType<Tapo> {
    plugin::<Tapo>("tapo").health_get(|tapo, _| Ok(tapo.health()))
}

impl Plugin for Tapo {
    type Config = BTreeMap<String, String>;

    fn create(_host: Host, _config: Self::Config) -> Result<Self> {
        Ok(Tapo)
    }
}

impl Tapo {
    fn health(&self) -> HealthReport {
        HealthReport::new(PluginHealthStatus::Healthy).with_message("No devices yet.")
    }
}
