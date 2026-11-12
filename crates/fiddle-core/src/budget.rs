use std::fmt;

#[derive(Debug, thiserror::Error, Clone, Copy, Eq, PartialEq)]
pub enum BudgetError {
    #[error("the {0} total does not fit in 64 bits")]
    Overflow(&'static str),

    #[error("{0} is 0, a bound no work can satisfy")]
    ZeroLimit(Limit),

    #[error("the deadline at {expires_at_unix_ms} ms has passed; the time is {now_unix_ms} ms")]
    Expired {
        expires_at_unix_ms: u64,
        now_unix_ms: u64,
    },

    #[error("{limit} is {max}, and this request would bring the total to {wanted}")]
    Exhausted { limit: Limit, wanted: u64, max: u64 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Limit {
    Calls,
    ProcessedTokens,
    CostMicros,
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Limit::Calls => "max_calls",
            Limit::ProcessedTokens => "max_processed_tokens",
            Limit::CostMicros => "max_cost_micros",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLimits {
    pub max_calls: u64,
    pub max_processed_tokens: u64,
    pub max_cost_micros: Option<u64>,
    pub expires_at_unix_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub fresh_input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRates {
    pub fresh_input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spent {
    pub calls: u64,
    pub processed_tokens: u64,
    pub cost_micros: u64,
}

impl Usage {
    pub fn processed_tokens(&self) -> Result<u64, BudgetError> {
        sum(
            "processed_tokens",
            [
                self.fresh_input,
                self.cache_read,
                self.cache_write,
                self.output,
            ],
        )
    }

    pub fn checked_add(&self, other: &Usage) -> Result<Usage, BudgetError> {
        Ok(Usage {
            fresh_input: add("fresh_input", self.fresh_input, other.fresh_input)?,
            cache_read: add("cache_read", self.cache_read, other.cache_read)?,
            cache_write: add("cache_write", self.cache_write, other.cache_write)?,
            output: add("output", self.output, other.output)?,
        })
    }
}

impl TokenRates {
    pub fn charge(&self, usage: &Usage) -> Result<u64, BudgetError> {
        let overflow = || BudgetError::Overflow("cost_micros");
        let scaled = [
            (usage.fresh_input, self.fresh_input),
            (usage.cache_read, self.cache_read),
            (usage.cache_write, self.cache_write),
            (usage.output, self.output),
        ]
        .into_iter()
        .try_fold(0u128, |total, (tokens, rate)| {
            total.checked_add(u128::from(tokens) * u128::from(rate))
        })
        .ok_or_else(overflow)?;
        u64::try_from(scaled.div_ceil(1_000_000)).map_err(|_| overflow())
    }

    pub fn dearest_input(&self) -> u64 {
        self.fresh_input.max(self.cache_read).max(self.cache_write)
    }
}

impl Spent {
    pub fn checked_add(&self, other: &Spent) -> Result<Spent, BudgetError> {
        Ok(Spent {
            calls: add("calls", self.calls, other.calls)?,
            processed_tokens: add(
                "processed_tokens",
                self.processed_tokens,
                other.processed_tokens,
            )?,
            cost_micros: add("cost_micros", self.cost_micros, other.cost_micros)?,
        })
    }
}

impl BudgetLimits {
    pub fn admit(
        &self,
        spent: &Spent,
        request: &Spent,
        now_unix_ms: u64,
    ) -> Result<Spent, BudgetError> {
        self.validate()?;
        if now_unix_ms >= self.expires_at_unix_ms {
            return Err(BudgetError::Expired {
                expires_at_unix_ms: self.expires_at_unix_ms,
                now_unix_ms,
            });
        }
        let total = spent.checked_add(request)?;
        within(Limit::Calls, total.calls, Some(self.max_calls))?;
        within(
            Limit::ProcessedTokens,
            total.processed_tokens,
            Some(self.max_processed_tokens),
        )?;
        within(Limit::CostMicros, total.cost_micros, self.max_cost_micros)?;
        Ok(total)
    }

    pub fn validate(&self) -> Result<(), BudgetError> {
        for (limit, value) in [
            (Limit::Calls, Some(self.max_calls)),
            (Limit::ProcessedTokens, Some(self.max_processed_tokens)),
            (Limit::CostMicros, self.max_cost_micros),
        ] {
            if value == Some(0) {
                return Err(BudgetError::ZeroLimit(limit));
            }
        }
        Ok(())
    }
}

fn within(limit: Limit, wanted: u64, max: Option<u64>) -> Result<(), BudgetError> {
    match max {
        Some(max) if wanted > max => Err(BudgetError::Exhausted { limit, wanted, max }),
        _ => Ok(()),
    }
}

fn add(quantity: &'static str, left: u64, right: u64) -> Result<u64, BudgetError> {
    left.checked_add(right)
        .ok_or(BudgetError::Overflow(quantity))
}

fn sum<const N: usize>(quantity: &'static str, parts: [u64; N]) -> Result<u64, BudgetError> {
    parts
        .into_iter()
        .try_fold(0u64, |total, part| add(quantity, total, part))
}
