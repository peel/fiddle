use fiddle_runtime::factory::effect_delivery::{ByKey, Grant};

fn replay(grant: &Grant<ByKey>) -> Grant<ByKey> {
    grant.clone()
}

fn main() {
    let _ = replay;
}
