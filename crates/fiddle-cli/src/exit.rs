use fiddle_core::RunOutcome;

pub const INVALID_INPUT: u8 = 2;

pub const RETRYABLE: u8 = 11;

pub enum Exit<'a> {
    Ran(&'a RunOutcome),
    InvalidInput,
    Retryable,
    Waiting,
    Rejected,
    Failed,
}

pub fn code(exit: Exit<'_>) -> u8 {
    match exit {
        Exit::Ran(RunOutcome::Completed) => 0,
        Exit::Ran(RunOutcome::Suspended { .. }) | Exit::Waiting => 10,
        Exit::Ran(RunOutcome::Retryable { .. }) | Exit::Retryable => RETRYABLE,
        Exit::Ran(RunOutcome::Rejected { .. }) | Exit::Rejected => 12,
        Exit::Ran(RunOutcome::Failed { .. }) | Exit::Failed => 20,
        Exit::InvalidInput => INVALID_INPUT,
    }
}
