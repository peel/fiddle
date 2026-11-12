use fiddle_runtime::core::{BudgetError, BudgetLimits, Limit, Spent, TokenRates, Usage};
use fiddle_runtime::factory::budget::{
    admit_money, normalize, reported, reserve, settle, AccountingError, CacheReport, Cost,
    PriceProfile, Pricing, ProviderContract, ReasoningReport, Reported, RequestBound, UsageShape,
};
use rig_core::completion::Usage as ProviderUsage;
use serde_json::{json, Value};

const CACHE_BESIDE: UsageShape = UsageShape {
    cache: CacheReport::BesideInput,
    reasoning: ReasoningReport::InsideOutput,
};
const CACHE_AND_REASONING_INSIDE: UsageShape = UsageShape {
    cache: CacheReport::InsideInput,
    reasoning: ReasoningReport::InsideOutput,
};
const REASONING_BESIDE: UsageShape = UsageShape {
    cache: CacheReport::InsideInput,
    reasoning: ReasoningReport::BesideOutput,
};

const TOKENS_PER_RATE: u64 = 1_000_000;

#[test]
fn define_pure_token_and_price_accounting_without_overflow() {
    let measured = exercise(
        json!({"usage":{"fresh_input":10,"cache_read":100,"cache_write":20,"output":30},"rate_per_token_micros":{"fresh_input":4,"cache_read":1,"cache_write":5,"output":8}}),
    );
    assert_eq!(measured["processed_tokens"], json!(160));
    assert_eq!(measured["cost_micros"], json!(480));
    assert_eq!(measured["overflow_refused"], json!(true));
    assert_eq!(measured["unsupported_money_bound_refused"], json!(true));
}

fn exercise(input: Value) -> Value {
    let usage = usage_of(&input["usage"]);
    let rates = rates_of(&input["rate_per_token_micros"]);
    let processed = usage
        .processed_tokens()
        .expect("the fixed vector is in range");
    let cost = rates
        .charge(&usage)
        .expect("the fixed vector is priced in range");

    let past_tokens = Usage {
        fresh_input: u64::MAX,
        output: 1,
        ..usage
    }
    .processed_tokens();
    let past_price = TokenRates {
        output: u64::MAX,
        ..rates
    }
    .charge(&Usage {
        output: u64::MAX,
        ..usage
    });
    let overflow_refused = matches!(past_tokens, Err(BudgetError::Overflow(_)))
        && matches!(past_price, Err(BudgetError::Overflow(_)));

    let silent = ProviderContract {
        shape: CACHE_BESIDE,
        reports_usage: false,
        caps_output: true,
    };
    let unpriced = admit_money(&limits(Some(1_000)), None);
    let unbounded = Pricing::conservative(profile("r1", rates), silent);
    let unsupported_money_bound_refused =
        matches!(unpriced, Err(AccountingError::MoneyWithoutPrice))
            && matches!(unbounded, Err(AccountingError::UnsupportedMoneyBound(_)));

    json!({
        "processed_tokens": processed,
        "cost_micros": cost,
        "overflow_refused": overflow_refused,
        "unsupported_money_bound_refused": unsupported_money_bound_refused,
    })
}

#[test]
fn three_provider_usage_shapes_normalize_to_one_disjoint_vector() {
    let expected = Usage {
        fresh_input: 10,
        cache_read: 100,
        cache_write: 20,
        output: 30,
    };
    let anthropic = ProviderUsage {
        input_tokens: 10,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 20,
        output_tokens: 30,
        total_tokens: 160,
        ..ProviderUsage::new()
    };
    let openai = ProviderUsage {
        input_tokens: 130,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 20,
        output_tokens: 30,
        reasoning_tokens: 12,
        total_tokens: 160,
        ..ProviderUsage::new()
    };
    let gemini = ProviderUsage {
        input_tokens: 123,
        tool_use_prompt_tokens: 7,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 20,
        output_tokens: 18,
        reasoning_tokens: 12,
        total_tokens: 160,
    };

    for (name, shape, reported) in [
        ("cache beside input", CACHE_BESIDE, anthropic),
        (
            "cache and reasoning inside",
            CACHE_AND_REASONING_INSIDE,
            openai,
        ),
        ("reasoning beside output", REASONING_BESIDE, gemini),
    ] {
        let normalized = normalize(&reporting(shape), &reported);
        assert_eq!(
            normalized,
            Ok(Reported::Usage(expected)),
            "{name}: each provider token is counted in exactly one category"
        );
        assert_eq!(
            expected.processed_tokens(),
            Ok(reported.total_tokens),
            "{name}: the disjoint vector sums to the provider's own total"
        );
    }
}

#[test]
fn a_shape_that_counts_cache_twice_is_refused_by_the_provider_total() {
    let openai = ProviderUsage {
        input_tokens: 130,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 20,
        output_tokens: 30,
        total_tokens: 160,
        ..ProviderUsage::new()
    };
    assert_eq!(
        normalize(&reporting(CACHE_BESIDE), &openai),
        Err(AccountingError::TotalMismatch {
            reported: 160,
            normalized: 280
        })
    );
    let gemini = ProviderUsage {
        input_tokens: 130,
        cached_input_tokens: 100,
        output_tokens: 18,
        reasoning_tokens: 12,
        total_tokens: 160,
        ..ProviderUsage::new()
    };
    assert_eq!(
        normalize(&reporting(CACHE_AND_REASONING_INSIDE), &gemini),
        Err(AccountingError::TotalMismatch {
            reported: 160,
            normalized: 148
        })
    );
}

#[test]
fn counters_that_cannot_hold_their_parts_are_refused() {
    let cache_past_input = ProviderUsage {
        input_tokens: 50,
        cached_input_tokens: 100,
        output_tokens: 1,
        ..ProviderUsage::new()
    };
    assert_eq!(
        normalize(&reporting(CACHE_AND_REASONING_INSIDE), &cache_past_input),
        Err(AccountingError::CacheExceedsInput {
            cache: 100,
            input: 50
        })
    );
    let reasoning_past_output = ProviderUsage {
        input_tokens: 5,
        output_tokens: 3,
        reasoning_tokens: 4,
        ..ProviderUsage::new()
    };
    assert_eq!(
        normalize(
            &reporting(CACHE_AND_REASONING_INSIDE),
            &reasoning_past_output
        ),
        Err(AccountingError::ReasoningExceedsOutput {
            reasoning: 4,
            output: 3
        })
    );
}

#[test]
fn a_response_with_no_counters_is_missing_usage_not_zero_usage() {
    assert_eq!(
        normalize(&reporting(CACHE_BESIDE), &ProviderUsage::new()),
        Ok(Reported::Missing)
    );
    let one = ProviderUsage {
        output_tokens: 1,
        ..ProviderUsage::new()
    };
    assert_eq!(
        normalize(&reporting(CACHE_BESIDE), &one),
        Ok(Reported::Usage(Usage {
            fresh_input: 0,
            cache_read: 0,
            cache_write: 0,
            output: 1
        }))
    );
}

#[test]
fn arithmetic_at_the_u64_boundary_holds_and_one_past_it_is_refused() {
    let full = Usage {
        fresh_input: u64::MAX,
        cache_read: 0,
        cache_write: 0,
        output: 0,
    };
    assert_eq!(full.processed_tokens(), Ok(u64::MAX));
    for past in [
        Usage {
            cache_read: 1,
            ..full
        },
        Usage {
            cache_write: 1,
            ..full
        },
        Usage { output: 1, ..full },
    ] {
        assert_eq!(
            past.processed_tokens(),
            Err(BudgetError::Overflow("processed_tokens"))
        );
    }

    let unit = TokenRates {
        fresh_input: TOKENS_PER_RATE,
        cache_read: TOKENS_PER_RATE,
        cache_write: TOKENS_PER_RATE,
        output: TOKENS_PER_RATE,
    };
    assert_eq!(unit.charge(&full), Ok(u64::MAX));
    assert_eq!(
        TokenRates {
            fresh_input: TOKENS_PER_RATE + 1,
            ..unit
        }
        .charge(&full),
        Err(BudgetError::Overflow("cost_micros"))
    );
    assert_eq!(
        unit.charge(&Usage { output: 1, ..full }),
        Err(BudgetError::Overflow("cost_micros"))
    );

    assert_eq!(
        full.checked_add(&Usage {
            fresh_input: 1,
            cache_read: 0,
            cache_write: 0,
            output: 0
        }),
        Err(BudgetError::Overflow("fresh_input"))
    );

    let wide = BudgetLimits {
        max_calls: u64::MAX,
        max_processed_tokens: u64::MAX,
        max_cost_micros: Some(u64::MAX),
        expires_at_unix_ms: u64::MAX,
    };
    let spent = Spent {
        calls: 1,
        processed_tokens: u64::MAX - 1,
        cost_micros: 0,
    };
    let one_token = Spent {
        calls: 1,
        processed_tokens: 1,
        cost_micros: 0,
    };
    assert_eq!(
        wide.admit(&spent, &one_token, 0),
        Ok(Spent {
            calls: 2,
            processed_tokens: u64::MAX,
            cost_micros: 0
        })
    );
    assert_eq!(
        wide.admit(
            &spent,
            &Spent {
                processed_tokens: 2,
                ..one_token
            },
            0
        ),
        Err(BudgetError::Overflow("processed_tokens"))
    );
}

#[test]
fn the_deadline_is_compared_against_the_instant_the_runtime_passes() {
    let limits = limits(None);
    let nothing = Spent::default();
    let call = Spent {
        calls: 1,
        ..Spent::default()
    };
    assert!(limits.admit(&nothing, &call, 9_999).is_ok());
    for now in [10_000, 10_001, u64::MAX] {
        assert_eq!(
            limits.admit(&nothing, &call, now),
            Err(BudgetError::Expired {
                expires_at_unix_ms: 10_000,
                now_unix_ms: now
            })
        );
    }
}

#[test]
fn zero_limits_are_refused_by_name() {
    let call = Spent {
        calls: 1,
        ..Spent::default()
    };
    for (limits, limit) in [
        (
            BudgetLimits {
                max_calls: 0,
                ..limits(None)
            },
            Limit::Calls,
        ),
        (
            BudgetLimits {
                max_processed_tokens: 0,
                ..limits(None)
            },
            Limit::ProcessedTokens,
        ),
        (limits(Some(0)), Limit::CostMicros),
    ] {
        assert_eq!(
            limits.admit(&Spent::default(), &call, 0),
            Err(BudgetError::ZeroLimit(limit))
        );
    }
    assert!(limits(Some(1)).admit(&Spent::default(), &call, 0).is_ok());
}

#[test]
fn each_limit_admits_up_to_itself_and_refuses_past_it() {
    let limits = limits(Some(500));
    let spent = Spent {
        calls: 3,
        processed_tokens: 900,
        cost_micros: 400,
    };
    let fits = Spent {
        calls: 1,
        processed_tokens: 100,
        cost_micros: 100,
    };
    assert_eq!(
        limits.admit(&spent, &fits, 0),
        Ok(Spent {
            calls: 4,
            processed_tokens: 1_000,
            cost_micros: 500
        })
    );
    for (request, limit, wanted, max) in [
        (Spent { calls: 2, ..fits }, Limit::Calls, 5, 4),
        (
            Spent {
                processed_tokens: 101,
                ..fits
            },
            Limit::ProcessedTokens,
            1_001,
            1_000,
        ),
        (
            Spent {
                cost_micros: 101,
                ..fits
            },
            Limit::CostMicros,
            501,
            500,
        ),
    ] {
        assert_eq!(
            limits.admit(&spent, &request, 0),
            Err(BudgetError::Exhausted { limit, wanted, max })
        );
    }
}

#[test]
fn a_money_limit_needs_a_conservative_provider_contract() {
    let rates = spec_rates();
    let complete = ProviderContract {
        shape: CACHE_BESIDE,
        reports_usage: true,
        caps_output: true,
    };
    let pricing = Pricing::conservative(profile("r1", rates), complete).expect("conservative");
    assert_eq!(admit_money(&limits(Some(1_000)), Some(&pricing)), Ok(()));
    assert_eq!(admit_money(&limits(None), None), Ok(()));
    assert_eq!(
        admit_money(&limits(Some(1_000)), None),
        Err(AccountingError::MoneyWithoutPrice)
    );
    for contract in [
        ProviderContract {
            reports_usage: false,
            ..complete
        },
        ProviderContract {
            caps_output: false,
            ..complete
        },
        ProviderContract {
            shape: REASONING_BESIDE,
            ..complete
        },
    ] {
        assert!(matches!(
            Pricing::conservative(profile("r1", rates), contract),
            Err(AccountingError::UnsupportedMoneyBound(_))
        ));
    }
    assert_eq!(
        ProviderContract {
            shape: REASONING_BESIDE,
            ..complete
        }
        .bounds_requests(),
        Err(AccountingError::UnboundedRequest(
            "the provider reports reasoning beside output, so its output cap does not bound \
             reasoning"
        )),
        "an output cap that leaves reasoning out cannot bound a request, priced or not"
    );
    assert_eq!(complete.bounds_requests(), Ok(()));
    assert_eq!(
        PriceProfile::new("", "USD", rates),
        Err(AccountingError::EmptyField("revision"))
    );
    assert_eq!(
        PriceProfile::new("r1", "", rates),
        Err(AccountingError::EmptyField("currency"))
    );
}

#[test]
fn a_reservation_prices_every_input_token_at_the_dearest_input_rate_and_keeps_the_revision() {
    let pricing = pricing("r1");
    let bound = RequestBound {
        max_input_tokens: 1_000,
        max_output_tokens: 200,
    };
    let reservation = reserve(bound, Some(&pricing)).expect("in range");
    assert_eq!(reservation.calls, 1);
    assert_eq!(reservation.processed_tokens, 1_200);
    let estimate = reservation.cost.clone().expect("priced");
    assert_eq!(estimate.micros, 1_000 * 5 + 200 * 8);
    assert_eq!(estimate.revision.as_str(), "r1");

    let unpriced = reserve(bound, None).expect("in range");
    assert_eq!(unpriced.cost, None);
    assert_eq!(unpriced.processed_tokens, 1_200);

    assert_eq!(
        reserve(
            RequestBound {
                max_input_tokens: u64::MAX,
                max_output_tokens: 1
            },
            None
        ),
        Err(AccountingError::Budget(BudgetError::Overflow(
            "processed_tokens"
        )))
    );
}

#[test]
fn settlement_keeps_reported_charges_apart_from_estimates() {
    let pricing = pricing("r1");
    let reservation = reserve(
        RequestBound {
            max_input_tokens: 1_000,
            max_output_tokens: 200,
        },
        Some(&pricing),
    )
    .expect("in range");
    let usage = Usage {
        fresh_input: 10,
        cache_read: 100,
        cache_write: 20,
        output: 30,
    };

    let estimated = settle(&reservation, Reported::Usage(usage), None).expect("settled");
    assert_eq!(estimated.processed_tokens, 160);
    match estimated.cost {
        Some(Cost::Estimated(ref cost)) => {
            assert_eq!(cost.micros, 480);
            assert_eq!(cost.revision.as_str(), "r1");
        }
        ref other => panic!("an unreported charge is an estimate: {other:?}"),
    }
    assert_eq!(estimated.overrun, None);

    let reported = settle(&reservation, Reported::Usage(usage), Some(455)).expect("settled");
    assert_eq!(reported.cost, Some(Cost::Reported { micros: 455 }));
    assert_eq!(reported.spent().cost_micros, 455);

    let lost = settle(&reservation, Reported::Missing, None).expect("settled");
    assert_eq!(lost.calls, 1);
    assert_eq!(
        lost.processed_tokens, 1_200,
        "unknown usage consumes the whole reservation"
    );
    assert_eq!(lost.cost, reservation.cost.clone().map(Cost::Estimated));
    assert_eq!(lost.usage, None);
}

#[test]
fn a_reservation_settles_at_the_price_it_recorded_after_the_profile_changes() {
    let reservation = reserve(
        RequestBound {
            max_input_tokens: 1_000,
            max_output_tokens: 200,
        },
        Some(&pricing("r1")),
    )
    .expect("in range");
    assert_eq!(
        reservation.cost.as_ref().map(|cost| cost.rates),
        Some(spec_rates())
    );
    let encoded = serde_json::to_value(&reservation).unwrap();
    assert_eq!(
        encoded["cost"]["rates"],
        json!({"fresh_input": 4_000_000, "cache_read": 1_000_000, "cache_write": 5_000_000, "output": 8_000_000})
    );
    let decoded: fiddle_runtime::factory::budget::Reservation =
        serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, reservation);

    let dearer = Pricing::conservative(
        profile(
            "r2",
            TokenRates {
                fresh_input: 40_000_000,
                cache_read: 10_000_000,
                cache_write: 50_000_000,
                output: 80_000_000,
            },
        ),
        ProviderContract {
            shape: CACHE_BESIDE,
            reports_usage: true,
            caps_output: true,
        },
    )
    .expect("conservative");
    let usage = Usage {
        fresh_input: 10,
        cache_read: 100,
        cache_write: 20,
        output: 30,
    };
    let fresh = reserve(
        RequestBound {
            max_input_tokens: 1_000,
            max_output_tokens: 200,
        },
        Some(&dearer),
    )
    .expect("in range");
    let old = settle(&decoded, Reported::Usage(usage), None).expect("settled");
    let new = settle(&fresh, Reported::Usage(usage), None).expect("settled");
    match (old.cost, new.cost) {
        (Some(Cost::Estimated(old)), Some(Cost::Estimated(new))) => {
            assert_eq!((old.micros, old.revision.as_str()), (480, "r1"));
            assert_eq!((new.micros, new.revision.as_str()), (4_800, "r2"));
        }
        other => panic!("both settle as estimates: {other:?}"),
    }
}

#[test]
fn usage_that_cannot_be_normalized_after_dispatch_consumes_the_reservation() {
    let pricing = pricing("r1");
    let reservation = reserve(
        RequestBound {
            max_input_tokens: 1_000,
            max_output_tokens: 200,
        },
        Some(&pricing),
    )
    .expect("in range");
    let cases = [
        (
            CACHE_BESIDE,
            provider(10, 100, 20, 30, 0, 999),
            "total_mismatch",
        ),
        (
            CACHE_AND_REASONING_INSIDE,
            provider(10, 100, 20, 30, 0, 0),
            "cache_exceeds_input",
        ),
        (
            CACHE_BESIDE,
            provider(10, 0, 0, 30, 31, 0),
            "reasoning_exceeds_output",
        ),
    ];
    for (shape, usage, expected) in cases {
        let unreadable = reported(&reporting(shape), &usage);
        let name = match &unreadable {
            Reported::Unreadable(AccountingError::TotalMismatch { .. }) => "total_mismatch",
            Reported::Unreadable(AccountingError::CacheExceedsInput { .. }) => {
                "cache_exceeds_input"
            }
            Reported::Unreadable(AccountingError::ReasoningExceedsOutput { .. }) => {
                "reasoning_exceeds_output"
            }
            other => panic!("{expected}: the usage is unreadable, not {other:?}"),
        };
        assert_eq!(name, expected);
        let debit = settle(&reservation, unreadable, None).expect("settled");
        assert_eq!(
            (debit.calls, debit.processed_tokens, debit.usage),
            (1, 1_200, None),
            "{expected}"
        );
        assert_eq!(
            debit.cost,
            reservation.cost.clone().map(Cost::Estimated),
            "{expected}"
        );
    }
    assert_eq!(
        reported(&reporting(CACHE_BESIDE), &provider(10, 100, 20, 30, 0, 160)),
        Reported::Usage(Usage {
            fresh_input: 10,
            cache_read: 100,
            cache_write: 20,
            output: 30,
        })
    );
}

#[test]
fn usage_past_the_reservation_is_settled_in_full_and_names_its_overrun() {
    let reservation = reserve(
        RequestBound {
            max_input_tokens: 100,
            max_output_tokens: 20,
        },
        Some(&pricing("r1")),
    )
    .expect("in range");
    assert_eq!(reservation.spent().cost_micros, 100 * 5 + 20 * 8);
    let usage = Usage {
        fresh_input: 110,
        cache_read: 0,
        cache_write: 0,
        output: 20,
    };
    let debit = settle(&reservation, Reported::Usage(usage), None).expect("settled");
    assert_eq!(debit.processed_tokens, 130);
    assert_eq!(debit.spent().cost_micros, 110 * 4 + 20 * 8);
    assert_eq!(
        debit.overrun,
        Some(Spent {
            calls: 0,
            processed_tokens: 10,
            cost_micros: 0
        })
    );
    let charged = settle(&reservation, Reported::Usage(usage), Some(700)).expect("settled");
    assert_eq!(
        charged.overrun,
        Some(Spent {
            calls: 0,
            processed_tokens: 10,
            cost_micros: 40
        })
    );
    let within = Usage {
        fresh_input: 100,
        output: 20,
        ..usage
    };
    assert_eq!(
        settle(&reservation, Reported::Usage(within), None)
            .expect("settled")
            .overrun,
        None
    );
}

fn provider(
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    reasoning: u64,
    total: u64,
) -> ProviderUsage {
    let mut usage = ProviderUsage::new();
    usage.input_tokens = input;
    usage.cached_input_tokens = cached;
    usage.cache_creation_input_tokens = written;
    usage.output_tokens = output;
    usage.reasoning_tokens = reasoning;
    usage.total_tokens = total;
    usage
}

fn usage_of(value: &Value) -> Usage {
    Usage {
        fresh_input: number(value, "fresh_input"),
        cache_read: number(value, "cache_read"),
        cache_write: number(value, "cache_write"),
        output: number(value, "output"),
    }
}

fn rates_of(value: &Value) -> TokenRates {
    let per_million = |key| number(value, key) * TOKENS_PER_RATE;
    TokenRates {
        fresh_input: per_million("fresh_input"),
        cache_read: per_million("cache_read"),
        cache_write: per_million("cache_write"),
        output: per_million("output"),
    }
}

fn number(value: &Value, key: &str) -> u64 {
    value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} is not a u64 in {value}"))
}

fn spec_rates() -> TokenRates {
    TokenRates {
        fresh_input: 4_000_000,
        cache_read: 1_000_000,
        cache_write: 5_000_000,
        output: 8_000_000,
    }
}

fn profile(revision: &str, rates: TokenRates) -> PriceProfile {
    PriceProfile::new(revision, "USD", rates).expect("a named profile")
}

fn pricing(revision: &str) -> Pricing {
    Pricing::conservative(
        profile(revision, spec_rates()),
        ProviderContract {
            shape: CACHE_BESIDE,
            reports_usage: true,
            caps_output: true,
        },
    )
    .expect("conservative")
}

fn limits(max_cost_micros: Option<u64>) -> BudgetLimits {
    BudgetLimits {
        max_calls: 4,
        max_processed_tokens: 1_000,
        max_cost_micros,
        expires_at_unix_ms: 10_000,
    }
}

fn reporting(shape: UsageShape) -> ProviderContract {
    ProviderContract {
        shape,
        reports_usage: true,
        caps_output: true,
    }
}

#[test]
fn a_contract_that_reports_no_usage_normalizes_every_answer_to_missing() {
    let silent = ProviderContract {
        reports_usage: false,
        ..reporting(CACHE_BESIDE)
    };
    let counted = provider(10, 100, 20, 30, 0, 160);
    assert_eq!(normalize(&silent, &counted), Ok(Reported::Missing));
    assert!(matches!(
        normalize(&reporting(CACHE_BESIDE), &counted),
        Ok(Reported::Usage(_))
    ));
}

#[test]
fn rates_are_micros_per_million_tokens_and_a_charge_rounds_up_once() {
    let rates = TokenRates {
        fresh_input: 2_000_000,
        cache_read: 200_000,
        cache_write: 2_500_000,
        output: 10_000_000,
    };
    let charge = |fresh_input, cache_read, cache_write, output| {
        rates.charge(&Usage {
            fresh_input,
            cache_read,
            cache_write,
            output,
        })
    };
    assert_eq!(charge(0, 0, 0, 0), Ok(0));
    assert_eq!(charge(0, 1_000_000, 0, 0), Ok(200_000));
    assert_eq!(charge(0, 5, 0, 0), Ok(1));
    assert_eq!(charge(0, 1, 0, 0), Ok(1));
    assert_eq!(charge(0, 6, 0, 0), Ok(2));
    assert_eq!(charge(1, 1, 1, 1), Ok(15));
    assert_eq!(
        charge(1_000_000, 1_000_000, 1_000_000, 1_000_000),
        Ok(14_700_000)
    );
    let whole = TokenRates {
        fresh_input: 0,
        cache_read: 0,
        cache_write: 0,
        output: 1_000_000,
    };
    let most = Usage {
        output: u64::MAX,
        ..Usage::default()
    };
    assert_eq!(whole.charge(&most), Ok(u64::MAX));
    assert_eq!(
        TokenRates {
            output: 1_000_001,
            ..whole
        }
        .charge(&most),
        Err(BudgetError::Overflow("cost_micros"))
    );
}
