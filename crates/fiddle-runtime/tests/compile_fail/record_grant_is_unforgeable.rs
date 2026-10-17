use fiddle_runtime::core::{EffectId, PayloadHash};
use fiddle_runtime::factory::record_authority::AuthorizedRecordUpdate;

fn any<T>() -> T {
    panic!("a forged binding")
}

fn main() {
    let _forged = AuthorizedRecordUpdate {
        effect_id: EffectId("0000000000000000".to_string()),
        payload_hash: PayloadHash("0000000000000000".to_string()),
        binding: any(),
    };
}
