use fiddle_core::{BudgetError, BudgetLimits, Spent, TokenRates, Usage};

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum AccountingError {
    #[error(transparent)]
    Budget(#[from] BudgetError),

    #[error("a price profile needs a non-empty {0}")]
    EmptyField(&'static str),

    #[error("max_cost_micros needs a price profile, and none is selected")]
    MoneyWithoutPrice,

    #[error("the provider contract cannot bound a charge conservatively: {0}")]
    UnsupportedMoneyBound(&'static str),

    #[error("the provider reports {cache} cache tokens inside {input} input tokens")]
    CacheExceedsInput { cache: u64, input: u64 },

    #[error("the provider reports {reasoning} reasoning tokens inside {output} output tokens")]
    ReasoningExceedsOutput { reasoning: u64, output: u64 },

    #[error("the provider total is {reported} tokens; the normalized usage holds {normalized}")]
    TotalMismatch { reported: u64, normalized: u64 },

    #[error("the provider contract cannot bound a request: {0}")]
    UnboundedRequest(&'static str),
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PriceRevision(String);

impl PriceRevision {
    pub fn new(revision: &str) -> Result<PriceRevision, AccountingError> {
        match revision.is_empty() {
            true => Err(AccountingError::EmptyField("revision")),
            false => Ok(PriceRevision(revision.to_string())),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PriceRevision {
    type Error = AccountingError;

    fn try_from(revision: String) -> Result<PriceRevision, AccountingError> {
        PriceRevision::new(&revision)
    }
}

impl From<PriceRevision> for String {
    fn from(revision: PriceRevision) -> String {
        revision.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriceProfile {
    revision: PriceRevision,
    currency: String,
    rates: TokenRates,
}

impl PriceProfile {
    pub fn new(
        revision: &str,
        currency: &str,
        rates: TokenRates,
    ) -> Result<PriceProfile, AccountingError> {
        let revision = PriceRevision::new(revision)?;
        if currency.is_empty() {
            return Err(AccountingError::EmptyField("currency"));
        }
        Ok(PriceProfile {
            revision,
            currency: currency.to_string(),
            rates,
        })
    }

    pub fn revision(&self) -> &PriceRevision {
        &self.revision
    }

    pub fn currency(&self) -> &str {
        &self.currency
    }

    pub fn rates(&self) -> &TokenRates {
        &self.rates
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheReport {
    InsideInput,
    BesideInput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReasoningReport {
    InsideOutput,
    BesideOutput,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsageShape {
    pub cache: CacheReport,
    pub reasoning: ReasoningReport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProviderContract {
    pub shape: UsageShape,
    pub reports_usage: bool,
    pub caps_output: bool,
}

impl ProviderContract {
    pub fn bounds_requests(&self) -> Result<(), AccountingError> {
        if !self.caps_output {
            return Err(AccountingError::UnboundedRequest(
                "the provider does not enforce a maximum output token count",
            ));
        }
        if self.shape.reasoning == ReasoningReport::BesideOutput {
            return Err(AccountingError::UnboundedRequest(
                "the provider reports reasoning beside output, so its output cap does not \
                 bound reasoning",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pricing {
    profile: PriceProfile,
    contract: ProviderContract,
}

impl Pricing {
    pub fn conservative(
        profile: PriceProfile,
        contract: ProviderContract,
    ) -> Result<Pricing, AccountingError> {
        if !contract.reports_usage {
            return Err(AccountingError::UnsupportedMoneyBound(
                "the provider does not report usage for each request",
            ));
        }
        contract
            .bounds_requests()
            .map_err(|refused| match refused {
                AccountingError::UnboundedRequest(reason) => {
                    AccountingError::UnsupportedMoneyBound(reason)
                }
                other => other,
            })?;
        Ok(Pricing { profile, contract })
    }

    pub fn profile(&self) -> &PriceProfile {
        &self.profile
    }

    pub fn contract(&self) -> &ProviderContract {
        &self.contract
    }
}

pub fn admit_money(
    limits: &BudgetLimits,
    pricing: Option<&Pricing>,
) -> Result<(), AccountingError> {
    limits.validate()?;
    match (limits.max_cost_micros, pricing) {
        (Some(_), None) => Err(AccountingError::MoneyWithoutPrice),
        _ => Ok(()),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reported {
    Usage(Usage),
    Missing,
    Unreadable(AccountingError),
}

pub fn reported(contract: &ProviderContract, usage: &rig_core::completion::Usage) -> Reported {
    normalize(contract, usage).unwrap_or_else(Reported::Unreadable)
}

pub fn normalize(
    contract: &ProviderContract,
    usage: &rig_core::completion::Usage,
) -> Result<Reported, AccountingError> {
    let shape = contract.shape;
    if !contract.reports_usage || *usage == rig_core::completion::Usage::new() {
        return Ok(Reported::Missing);
    }
    let cache = add(
        "cache",
        usage.cached_input_tokens,
        usage.cache_creation_input_tokens,
    )?;
    let input = match shape.cache {
        CacheReport::BesideInput => usage.input_tokens,
        CacheReport::InsideInput => {
            usage
                .input_tokens
                .checked_sub(cache)
                .ok_or(AccountingError::CacheExceedsInput {
                    cache,
                    input: usage.input_tokens,
                })?
        }
    };
    let output = match shape.reasoning {
        ReasoningReport::InsideOutput if usage.reasoning_tokens > usage.output_tokens => {
            return Err(AccountingError::ReasoningExceedsOutput {
                reasoning: usage.reasoning_tokens,
                output: usage.output_tokens,
            })
        }
        ReasoningReport::InsideOutput => usage.output_tokens,
        ReasoningReport::BesideOutput => {
            add("output", usage.output_tokens, usage.reasoning_tokens)?
        }
    };
    let normalized = Usage {
        fresh_input: add("fresh_input", input, usage.tool_use_prompt_tokens)?,
        cache_read: usage.cached_input_tokens,
        cache_write: usage.cache_creation_input_tokens,
        output,
    };
    let processed = normalized.processed_tokens()?;
    if usage.total_tokens != 0 && usage.total_tokens != processed {
        return Err(AccountingError::TotalMismatch {
            reported: usage.total_tokens,
            normalized: processed,
        });
    }
    Ok(Reported::Usage(normalized))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestBound {
    pub max_input_tokens: u64,
    pub max_output_tokens: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimatedCost {
    pub micros: u64,
    pub revision: PriceRevision,
    pub rates: TokenRates,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cost {
    Reported { micros: u64 },
    Estimated(EstimatedCost),
}

impl Cost {
    pub fn micros(&self) -> u64 {
        match self {
            Cost::Reported { micros } => *micros,
            Cost::Estimated(estimate) => estimate.micros,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub calls: u64,
    pub processed_tokens: u64,
    pub cost: Option<EstimatedCost>,
}

impl Reservation {
    pub fn spent(&self) -> Spent {
        Spent {
            calls: self.calls,
            processed_tokens: self.processed_tokens,
            cost_micros: self.cost.as_ref().map_or(0, |cost| cost.micros),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Debit {
    pub calls: u64,
    pub processed_tokens: u64,
    pub cost: Option<Cost>,
    pub usage: Option<Usage>,
    pub overrun: Option<Spent>,
}

impl Debit {
    pub fn spent(&self) -> Spent {
        Spent {
            calls: self.calls,
            processed_tokens: self.processed_tokens,
            cost_micros: self.cost.as_ref().map_or(0, Cost::micros),
        }
    }

    fn measured_against(self, reservation: &Reservation) -> Debit {
        Debit {
            overrun: overrun(&self.spent(), &reservation.spent()),
            ..self
        }
    }
}

pub fn reserve(
    bound: RequestBound,
    pricing: Option<&Pricing>,
) -> Result<Reservation, AccountingError> {
    let ceiling = Usage {
        fresh_input: bound.max_input_tokens,
        cache_read: 0,
        cache_write: 0,
        output: bound.max_output_tokens,
    };
    let processed_tokens = ceiling.processed_tokens()?;
    let cost = pricing
        .map(|pricing| {
            let rates = pricing.profile.rates;
            let dearest = TokenRates {
                fresh_input: rates.dearest_input(),
                ..rates
            };
            dearest.charge(&ceiling).map(|micros| EstimatedCost {
                micros,
                revision: pricing.profile.revision.clone(),
                rates,
            })
        })
        .transpose()?;
    Ok(Reservation {
        calls: 1,
        processed_tokens,
        cost,
    })
}

pub fn settle(
    reservation: &Reservation,
    reported: Reported,
    provider_charge_micros: Option<u64>,
) -> Result<Debit, AccountingError> {
    let usage = match reported {
        Reported::Missing | Reported::Unreadable(_) => {
            return Ok(Debit {
                calls: reservation.calls,
                processed_tokens: reservation.processed_tokens,
                cost: match provider_charge_micros {
                    Some(micros) => Some(Cost::Reported { micros }),
                    None => reservation.cost.clone().map(Cost::Estimated),
                },
                usage: None,
                overrun: None,
            }
            .measured_against(reservation))
        }
        Reported::Usage(usage) => usage,
    };
    let cost = match (provider_charge_micros, &reservation.cost) {
        (Some(micros), _) => Some(Cost::Reported { micros }),
        (None, None) => None,
        (None, Some(reserved)) => Some(Cost::Estimated(EstimatedCost {
            micros: reserved.rates.charge(&usage)?,
            ..reserved.clone()
        })),
    };
    Ok(Debit {
        calls: reservation.calls,
        processed_tokens: usage.processed_tokens()?,
        cost,
        usage: Some(usage),
        overrun: None,
    }
    .measured_against(reservation))
}

pub fn overrun(charged: &Spent, allowed: &Spent) -> Option<Spent> {
    let excess = Spent {
        calls: charged.calls.saturating_sub(allowed.calls),
        processed_tokens: charged
            .processed_tokens
            .saturating_sub(allowed.processed_tokens),
        cost_micros: charged.cost_micros.saturating_sub(allowed.cost_micros),
    };
    (excess != Spent::default()).then_some(excess)
}

fn add(quantity: &'static str, left: u64, right: u64) -> Result<u64, AccountingError> {
    left.checked_add(right)
        .ok_or(AccountingError::Budget(BudgetError::Overflow(quantity)))
}
