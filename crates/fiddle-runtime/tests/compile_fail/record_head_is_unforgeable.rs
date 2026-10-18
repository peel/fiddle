use fiddle_runtime::factory::record::{RecordHead, WorkRecord};

fn forged(revision: String, record: WorkRecord) -> RecordHead {
    RecordHead { revision, record }
}

fn main() {
    let _ = forged;
}
