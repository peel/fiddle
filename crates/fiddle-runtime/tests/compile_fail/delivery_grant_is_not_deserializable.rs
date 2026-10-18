use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};

fn forge() -> Grant<ByKey> {
    serde_json::from_str("{}").unwrap()
}

fn main() {
    let _ = forge;
}
