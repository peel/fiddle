use fiddle_runtime::factory::record::RecordHead;

fn rewritten(mut head: RecordHead) -> RecordHead {
    head.record.leases.clear();
    head
}

fn main() {
    let _ = rewritten;
}
