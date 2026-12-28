use reeve_plugin::harness::Harness;
use serde_json::{Value, json};

use crate::tapo;

#[test]
fn an_instance_starts_reports_its_health_and_stops() {
    let harness = Harness::new(tapo());
    let instance = harness.create(json!({}));
    instance.start().unwrap();

    let report: Value = instance.call("health.get", &()).unwrap();

    assert_eq!(report["status"], "Healthy");
    instance.stop().unwrap();
}
