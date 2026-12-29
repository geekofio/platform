use anthropic::types::beta::messages::BetaUsage;
use serde_json::{Value, json};

use super::EstimateReason::{
    CacheLifetimeMissing, NegativeCount, ServerTool, Surcharge, UnknownIteration, UnknownModel,
};
use super::{Cost, EstimateReason, Floor, Tariff, Usage, bound, price};
use crate::{LongPrompt, Model, Prices};

fn prices(input: u64, output: u64, read: u64, five: u64, hour: u64) -> Prices {
    Prices {
        input,
        output,
        cache_read: read,
        cache_write_5m: five,
        cache_write_1h: hour,
    }
}

// Powers of ten apart, so that a count priced at the wrong rate shows.
fn table() -> Vec<Model> {
    vec![
        Model {
            id: "small".into(),
            prices: prices(1_000_000, 10_000_000, 100_000, 2_000_000, 3_000_000),
            long_prompt: Some(LongPrompt {
                above_tokens: 100_000,
                prices: prices(5_000_000, 50_000_000, 500_000, 6_000_000, 7_000_000),
            }),
        },
        Model {
            id: "large".into(),
            prices: prices(4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000),
            long_prompt: None,
        },
    ]
}

const HIGHEST: u64 = 50;

fn floor() -> Floor {
    Floor {
        request_bytes: 500,
        replayed: 0,
        max_output: 2_000,
    }
}

fn tariff(table: &[Model], ceiling: u64, bound: u64) -> Tariff<'_> {
    Tariff {
        table,
        ceiling,
        asked_global: true,
        fast_factor: 3,
        bound,
    }
}

fn priced(usage: Value, model: &str, asked_global: bool, bound: u64) -> (Cost, Usage) {
    let usage: BetaUsage = serde_json::from_value(usage).unwrap();
    let table = table();
    let mut tariff = tariff(&table, HIGHEST * 1_000_000, bound);
    tariff.asked_global = asked_global;
    let (cost, used, _) = price(&usage, model, tariff).unwrap();
    (cost, used)
}

fn of(usage: Value, model: &str) -> (Cost, Usage) {
    priced(usage, model, true, 0)
}

fn exact(usage: Value, model: &str) -> u64 {
    let (cost, _) = of(usage, model);
    assert_eq!(cost.upper_estimate, []);
    cost.micro_usd
}

fn upper(usage: Value, model: &str, reasons: &[EstimateReason]) -> u64 {
    let (cost, _) = of(usage, model);
    assert_eq!(cost.upper_estimate, reasons);
    assert!(cost.is_upper_estimate());
    cost.micro_usd
}

#[test]
fn each_count_has_its_own_price() {
    let usage = json!({
        "input_tokens": 1_000,
        "output_tokens": 200,
        "cache_read_input_tokens": 30,
        "cache_creation_input_tokens": 9,
        "cache_creation": {"ephemeral_5m_input_tokens": 4, "ephemeral_1h_input_tokens": 5},
    });
    // 1000*1 + 200*10 + 30*0.1 + 4*2 + 5*3
    assert_eq!(exact(usage.clone(), "small"), 1_000 + 2_000 + 3 + 8 + 15);
    // 1000*4 + 200*20 + 30*0.2 + 4*5 + 5*8
    assert_eq!(exact(usage.clone(), "large"), 4_000 + 4_000 + 6 + 20 + 40);
    let (cost, counted) = of(usage, "small");
    assert!(!cost.is_upper_estimate());
    let expected = Usage {
        input: 1_000,
        output: 200,
        cache_read: 30,
        cache_write_5m: 4,
        cache_write_1h: 5,
    };
    assert_eq!(counted, expected);
}

#[test]
fn a_part_of_a_millionth_rounds_up() {
    let one = json!({"input_tokens": 0, "output_tokens": 0, "cache_read_input_tokens": 1});
    assert_eq!(exact(one, "small"), 1);
    let eleven = json!({"input_tokens": 0, "output_tokens": 0, "cache_read_input_tokens": 11});
    assert_eq!(exact(eleven, "small"), 2);
    let none = json!({"input_tokens": 0, "output_tokens": 0});
    assert_eq!(exact(none, "small"), 0);
}

#[test]
fn the_long_prompt_tier_starts_one_token_above_its_threshold() {
    let at = |input: u64| json!({"input_tokens": input, "output_tokens": 1});
    assert_eq!(exact(at(99_999), "small"), 99_999 + 10);
    assert_eq!(exact(at(100_000), "small"), 100_000 + 10);
    assert_eq!(exact(at(100_001), "small"), 500_005 + 50);
}

#[test]
fn cached_tokens_count_towards_the_long_prompt_tier() {
    for (read, five, hour) in [(1, 0, 0), (0, 1, 0), (0, 0, 1)] {
        let usage = json!({
            "input_tokens": 100_000,
            "output_tokens": 0,
            "cache_read_input_tokens": read,
            "cache_creation_input_tokens": five + hour,
            "cache_creation": {"ephemeral_5m_input_tokens": five, "ephemeral_1h_input_tokens": hour},
        });
        // 100000*5, plus one cached token at 0.5, 6 or 7.
        let expected = 500_000 + u64::max(u64::max(read, five * 6), hour * 7);
        assert_eq!(exact(usage, "small"), expected);
    }
}

#[test]
fn an_unknown_model_is_charged_the_highest_price_for_every_token() {
    let usage = json!({
        "input_tokens": 10,
        "output_tokens": 20,
        "cache_read_input_tokens": 30,
        "cache_creation_input_tokens": 9,
        "cache_creation": {"ephemeral_5m_input_tokens": 4, "ephemeral_1h_input_tokens": 5},
    });
    assert_eq!(upper(usage, "other", &[UnknownModel]), 69 * HIGHEST);
}

#[test]
fn a_negative_count_is_never_charged_less_than_the_bound() {
    for field in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        let mut usage = json!({"input_tokens": 1, "output_tokens": 1});
        usage[field] = json!(-1);
        let (cost, _) = priced(usage, "large", true, 1_000_000);
        assert_eq!(cost.upper_estimate, [NegativeCount]);
        assert_eq!(cost.micro_usd, 1_000_000);
    }
    let large = json!({"input_tokens": 90_000, "output_tokens": -1});
    let (cost, _) = priced(large, "large", true, 1_000_000);
    assert_eq!(cost.micro_usd, 90_000 * HIGHEST);
}

#[test]
fn what_cannot_be_priced_is_never_charged_less_than_the_bound() {
    let bounded = |usage: Value| priced(usage, "large", true, 1_000_000).0.micro_usd;
    let unknown = listed(1, 1, vec![json!({"type": "something_new"})]);
    assert_eq!(bounded(unknown), 1_000_000);
    let compaction = listed(1, 1, vec![entry("compaction", None, 1, 1)]);
    assert_eq!(bounded(compaction), 1_000_000);
    let unlisted = listed(1, 1, vec![entry("message", Some("other"), 1, 1)]);
    assert_eq!(bounded(unlisted), 1_000_000);
    let fast = json!({"input_tokens": 1, "output_tokens": 1, "speed": "fast"});
    assert_eq!(bounded(fast), 1_000_000);
    // An estimate for a reason that leaves the counts whole is not raised to it.
    let other = json!({"input_tokens": 1, "output_tokens": 1});
    let (cost, _) = priced(other, "other", true, 1_000_000);
    assert_eq!(cost.micro_usd, 2 * HIGHEST);
}

#[test]
fn an_entry_of_a_new_kind_is_counted_on_top_of_the_totals() {
    let new = json!({"type": "something_new", "input_tokens": 1_000_000, "output_tokens": 3,
                     "cache_read_input_tokens": 5, "cache_creation_input_tokens": 7});
    let usage = listed(10, 10, vec![entry("message", Some("large"), 10, 10), new]);
    let (cost, counted) = of(usage, "large");
    assert_eq!(
        cost.upper_estimate,
        [UnknownIteration, CacheLifetimeMissing, UnknownModel]
    );
    // The totals, then both entries.
    assert_eq!(cost.micro_usd, (20 + 20 + 1_000_015) * HIGHEST);
    assert_eq!((counted.input, counted.cache_read), (1_000_010, 5));
}

#[test]
fn inference_outside_the_asked_geography_is_surcharged_unless_the_reply_says_global() {
    for geo in [None, Some("not_available"), Some("us")] {
        let mut usage = json!({"input_tokens": 100, "output_tokens": 0});
        if let Some(geo) = geo {
            usage["inference_geo"] = json!(geo);
        }
        let (cost, _) = priced(usage, "large", false, 0);
        assert_eq!(cost.upper_estimate, [Surcharge], "{geo:?}");
        assert_eq!(cost.micro_usd, 100 * HIGHEST * 11 / 10);
    }
    let global = json!({"input_tokens": 100, "output_tokens": 0, "inference_geo": "global"});
    assert_eq!(priced(global, "large", false, 0).0.micro_usd, 400);
}

#[test]
fn cache_writes_of_unknown_lifetime_are_an_upper_estimate() {
    let without = json!({"input_tokens": 1, "output_tokens": 1, "cache_creation_input_tokens": 8});
    assert_eq!(
        upper(without, "large", &[CacheLifetimeMissing]),
        10 * HIGHEST
    );
    let short = json!({
        "input_tokens": 1,
        "output_tokens": 1,
        "cache_creation_input_tokens": 8,
        "cache_creation": {"ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 0},
    });
    let (cost, counted) = of(short, "large");
    assert_eq!(cost.upper_estimate, [CacheLifetimeMissing]);
    assert_eq!((counted.cache_write_5m, counted.cache_write_1h), (3, 5));
    // A split that adds up to more than the total is charged as split.
    let over = json!({
        "input_tokens": 0,
        "output_tokens": 0,
        "cache_creation_input_tokens": 1,
        "cache_creation": {"ephemeral_5m_input_tokens": 2, "ephemeral_1h_input_tokens": 0},
    });
    assert_eq!(exact(over, "large"), 10);
}

#[test]
fn an_entry_of_another_kind_is_counted_by_its_cache_lifetimes_too() {
    for kind in ["compaction", "advisor_message", "something_new"] {
        let entry = json!({"type": kind, "model": "large", "input_tokens": 0, "output_tokens": 0,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
            "cache_creation": {"ephemeral_5m_input_tokens": 3, "ephemeral_1h_input_tokens": 4}});
        let (cost, counted) = of(listed(1, 0, vec![entry]), "large");
        assert_eq!(
            cost.upper_estimate,
            [UnknownIteration, UnknownModel],
            "{kind}"
        );
        assert_eq!(
            (counted.cache_write_5m, counted.cache_write_1h),
            (3, 4),
            "{kind}"
        );
        assert_eq!(cost.micro_usd, 8 * HIGHEST, "{kind}");
    }
}

#[test]
fn server_tools_are_flagged_only_when_they_cost_extra() {
    let used = |search: u64, fetch: u64| {
        json!({"input_tokens": 1, "output_tokens": 1,
               "server_tool_use": {"web_search_requests": search, "web_fetch_requests": fetch}})
    };
    assert_eq!(exact(used(0, 3), "large"), 24);
    assert_eq!(upper(used(1, 0), "large", &[ServerTool]), 2 * HIGHEST);
}

#[test]
fn a_rate_above_list_price_is_covered() {
    let with = |field: &str, value: &str| {
        let mut usage = json!({"input_tokens": 100, "output_tokens": 0});
        usage[field] = json!(value);
        usage
    };
    let list = 100 * HIGHEST;
    // The factor is on top of the ceiling, so the dearest model answering fast is covered.
    assert_eq!(
        upper(with("speed", "fast"), "large", &[Surcharge]),
        list * 3
    );
    assert_eq!(
        upper(with("inference_geo", "us"), "large", &[Surcharge]),
        list * 11 / 10
    );
    assert_eq!(
        upper(with("service_tier", "priority"), "large", &[Surcharge]),
        list * 11 / 10
    );
    for (field, value) in [
        ("speed", "standard"),
        ("inference_geo", "global"),
        ("inference_geo", "not_available"),
        ("service_tier", "standard"),
    ] {
        assert_eq!(exact(with(field, value), "large"), 400, "{field} {value}");
    }
}

fn entry(kind: &str, model: Option<&str>, input: i64, output: i64) -> Value {
    json!({"type": kind, "model": model, "input_tokens": input, "output_tokens": output,
           "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0})
}

fn listed(input: i64, output: i64, entries: Vec<Value>) -> Value {
    json!({"input_tokens": input, "output_tokens": output, "iterations": entries})
}

#[test]
fn every_attempt_is_priced_by_the_model_that_ran_it() {
    let usage = listed(
        40,
        4,
        vec![
            entry("message", Some("small"), 100, 1),
            entry("message", Some("small"), 100, 2),
            entry("fallback_message", Some("large"), 40, 4),
        ],
    );
    // 200*1 + 3*10, then 40*4 + 4*20.
    assert_eq!(exact(usage.clone(), "small"), 230 + 240);
    let counted = of(usage, "small").1;
    assert_eq!((counted.input, counted.output), (240, 7));
}

#[test]
fn each_attempt_has_its_own_long_prompt_tier() {
    let usage = listed(
        60_000,
        0,
        vec![
            entry("message", Some("small"), 60_000, 0),
            entry("message", Some("small"), 60_000, 0),
        ],
    );
    assert_eq!(exact(usage, "small"), 120_000);
}

#[test]
fn the_dearer_of_the_totals_and_the_list_is_charged() {
    let short = listed(100, 0, vec![entry("message", Some("large"), 1, 0)]);
    assert_eq!(exact(short, "large"), 400);
    let long = listed(1, 0, vec![entry("message", Some("large"), 100, 0)]);
    assert_eq!(exact(long, "large"), 400);
}

#[test]
fn an_entry_without_a_model_takes_the_answering_one_only_without_a_fallback() {
    let alone = listed(10, 0, vec![entry("message", None, 10, 0)]);
    assert_eq!(exact(alone, "large"), 40);
    let mixed = listed(
        10,
        0,
        vec![
            entry("message", None, 10, 0),
            entry("fallback_message", Some("large"), 10, 0),
        ],
    );
    assert_eq!(upper(mixed, "large", &[UnknownModel]), 30 * HIGHEST);
}

#[test]
fn an_unknown_model_in_the_list_is_an_upper_estimate() {
    let usage = listed(
        1,
        1,
        vec![
            entry("message", Some("other"), 100, 0),
            entry("fallback_message", Some("large"), 1, 1),
        ],
    );
    // The totals and both entries.
    assert_eq!(upper(usage, "large", &[UnknownModel]), 104 * HIGHEST);
}

#[test]
fn entries_this_crate_cannot_price_are_an_upper_estimate() {
    let compaction = listed(1, 1, vec![entry("compaction", None, 70, 7)]);
    let reasons = [UnknownIteration, UnknownModel];
    assert_eq!(upper(compaction, "large", &reasons), 79 * HIGHEST);
    let advisor = listed(1, 1, vec![entry("advisor_message", Some("large"), 70, 7)]);
    assert_eq!(upper(advisor, "large", &reasons), 79 * HIGHEST);
    let new = listed(1, 1, vec![json!({"type": "something_new"})]);
    let reasons = [UnknownIteration, UnknownModel];
    assert_eq!(upper(new, "large", &reasons), 2 * HIGHEST);
}

#[test]
fn a_cost_that_does_not_fit_is_an_error() {
    let dear = vec![Model {
        id: "dear".into(),
        prices: prices(u64::MAX, u64::MAX, u64::MAX, u64::MAX, u64::MAX),
        long_prompt: None,
    }];
    let most = i64::MAX;
    let over = |usage: Value, model: &str| {
        let usage: BetaUsage = serde_json::from_value(usage).unwrap();
        price(&usage, model, tariff(&dear, u64::MAX, 0))
    };
    let one = json!({"input_tokens": 1_000_000, "output_tokens": 1});
    assert_eq!(over(one, "dear"), None);
    let all = json!({"input_tokens": most, "output_tokens": most, "cache_read_input_tokens": most});
    assert_eq!(over(all.clone(), "dear"), None);
    assert_eq!(over(all, "unknown"), None);
    let repeated = listed(
        1,
        1,
        vec![
            entry("message", Some("dear"), most, 0),
            entry("message", Some("dear"), most, 0),
            entry("message", Some("dear"), most, 0),
        ],
    );
    assert_eq!(over(repeated, "dear"), None);
}

#[test]
fn the_bound_counts_the_prompt_and_the_output_of_every_attempt() {
    // 500 bytes and 1,000 hidden tokens in, 2,000 out, at one dollar a million tokens.
    let at = |attempts, tenths| bound(floor(), attempts, 1_000_000, tenths);
    assert_eq!(at(1, 10), 1_500 + 2_000);
    assert_eq!(at(2, 10), 3_000 + 2_000 + 4_000);
    assert_eq!(at(3, 10), 4_500 + 4_000 + 6_000);
    assert_eq!(at(1, 11), 3_850);
    assert_eq!(bound(floor(), 1, 1, 10), 1);
    let endless = Floor {
        request_bytes: u64::MAX,
        replayed: u64::MAX,
        max_output: u64::MAX,
    };
    assert_eq!(bound(endless, 2, u64::MAX, 11), u64::MAX);
    let replayed = Floor {
        replayed: 7_000,
        ..floor()
    };
    assert_eq!(bound(replayed, 2, 1_000_000, 10), 17_000 + 6_000);
}

#[test]
fn the_fast_factor_and_the_geography_surcharge_multiply() {
    let both = json!({"input_tokens": 100, "output_tokens": 0,
                      "speed": "fast", "inference_geo": "us"});
    assert_eq!(upper(both, "large", &[Surcharge]), 100 * HIGHEST * 33 / 10);
}

#[test]
fn the_totals_are_reported_unless_the_list_counts_more() {
    let tie = listed(5, 0, vec![entry("message", Some("large"), 0, 5)]);
    let counted = of(tie, "large").1;
    assert_eq!((counted.input, counted.output), (5, 0));
}

#[test]
fn the_totals_are_priced_by_the_answering_model_not_the_named_one() {
    let usage = listed(
        200,
        0,
        vec![entry("fallback_message", Some("small"), 100, 0)],
    );
    assert_eq!(exact(usage, "large"), 200);
}
