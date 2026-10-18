use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};

fn forge(grant: Grant<ByKey>) -> Grant<ByKey> {
    Grant {
        payload: "another".to_string(),
        ..grant
    }
}

fn main() {
    let _ = forge;
}
