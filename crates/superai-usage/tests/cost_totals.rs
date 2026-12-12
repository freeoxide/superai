//! Cost-engine total tests (USG-05): exact decimal sums, the
//! unavailable/zero/incomplete distinction, recorded-spend semantics.

// Lib deps that ride along as externs of this target without being
// referenced directly.

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use rusqlite as _;
    use serde as _;
    use superai_core as _;
    use superai_usage::cost::{
        CostEngine, CostError, CostPeriod, ModelRates, RateTable, RecordedUsage, ScanCoverage,
        Spend, UsageEvent, Usd,
    };
    use thiserror as _;
    use ureq as _;

    fn ts_utc(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> Timestamp {
        jiff::civil::date(year, month, day)
            .at(hour, minute, 0, 0)
            .to_zoned(jiff::tz::TimeZone::UTC)
            .unwrap_or_else(|e| panic!("utc datetime: {e}"))
            .timestamp()
    }

    fn event(
        timestamp: Timestamp,
        provider: &str,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
    ) -> UsageEvent {
        UsageEvent {
            timestamp,
            provider: provider.to_owned(),
            model: model.to_owned(),
            session_id: None,
            input_tokens,
            output_tokens,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
        }
    }

    fn session_event(
        timestamp: Timestamp,
        provider: &str,
        model: &str,
        session_id: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
    ) -> UsageEvent {
        let mut ev = event(timestamp, provider, model, input_tokens, output_tokens);
        ev.session_id = session_id.map(str::to_owned);
        ev
    }

    fn bundled_engine() -> CostEngine {
        CostEngine::new(RateTable::bundled().unwrap_or_else(|e| panic!("bundled: {e}")))
    }

    fn all_history() -> CostPeriod {
        CostPeriod::AllHistory
    }

    fn total(usage: &RecordedUsage) -> superai_usage::cost::PeriodReport {
        let now = ts_utc(2026, 10, 13, 12, 0);
        bundled_engine()
            .total(&all_history(), now, "UTC", usage)
            .unwrap_or_else(|e| panic!("total failed: {e}"))
    }

    #[test]
    fn one_million_tokens_costs_exactly_the_per_million_rate() {
        let table = RateTable::bundled().unwrap();
        for (provider, model) in [
            ("anthropic", "claude-sonnet-4-5"),
            ("anthropic", "claude-haiku-4-5"),
            ("anthropic", "claude-opus-4-5"),
            ("openai", "gpt-5.1"),
            ("openai", "gpt-5-mini"),
        ] {
            let rates = table
                .lookup(provider, model)
                .unwrap_or_else(|| panic!("{provider}/{model} missing from bundled table"));
            let usage = RecordedUsage {
                events: vec![
                    event(ts_utc(2026, 10, 13, 1, 0), provider, model, 1_000_000, 0),
                    event(ts_utc(2026, 10, 13, 2, 0), provider, model, 0, 1_000_000),
                ],
                unscanned_records: 0,
            };
            let report = total(&usage);
            match &report.total.spend {
                Spend::Exact(sum) => {
                    let expected = rates
                        .input
                        .checked_add(rates.output)
                        .unwrap_or_else(|| panic!("test rate sum overflow"));
                    assert_eq!(*sum, expected, "{provider}/{model}");
                }
                other => panic!("{provider}/{model}: expected Exact, got {other:?}"),
            }
        }
    }

    #[test]
    fn sub_million_token_counts_stay_exact_decimals() {
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "anthropic",
                "claude-sonnet-4-5",
                1,
                0,
            )],
            unscanned_records: 0,
        };
        let report = total(&usage);
        match &report.total.spend {
            Spend::Exact(sum) => assert_eq!(sum.to_string(), "0.000003"),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn fractional_rates_sum_without_binary_drift() {
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "openai",
                "gpt-5-mini",
                100_000,
                100_000,
            )],
            unscanned_records: 0,
        };
        let report = total(&usage);
        match &report.total.spend {
            Spend::Exact(sum) => assert_eq!(
                sum.to_string(),
                "0.225",
                "0.25/mtok over 100k plus 2/mtok over 100k must be exactly 0.025 + 0.2"
            ),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn no_matching_events_is_zero_while_recorded_free_usage_is_exact_zero() {
        let empty = RecordedUsage::default();
        assert_eq!(total(&empty).total.spend, Spend::Zero);

        let free = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "anthropic",
                "claude-sonnet-4-5",
                0,
                0,
            )],
            unscanned_records: 0,
        };
        assert_eq!(total(&free).total.spend, Spend::Exact(Usd::ZERO));
    }

    #[test]
    fn missing_pricing_yields_unavailable_with_the_model_named() {
        let usage = RecordedUsage {
            events: vec![
                event(
                    ts_utc(2026, 10, 13, 1, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    1_000_000,
                    1_000_000,
                ),
                event(ts_utc(2026, 10, 13, 2, 0), "xai", "grok-unknown", 500, 500),
                event(ts_utc(2026, 10, 13, 3, 0), "xai", "grok-unknown", 5, 5),
                event(ts_utc(2026, 10, 13, 4, 0), "zai", "glm-future", 1, 1),
                event(
                    ts_utc(2026, 10, 13, 5, 0),
                    "zai",
                    "glm-future",
                    10_000_000,
                    1_000,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        match &report.total.spend {
            Spend::Unavailable { missing_pricing } => {
                assert_eq!(
                    missing_pricing,
                    &["xai/grok-unknown".to_owned(), "zai/glm-future".to_owned()]
                );
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
        let priced_row = report
            .models
            .iter()
            .find(|row| row.model == "claude-sonnet-4-5")
            .unwrap_or_else(|| panic!("priced row dropped: {:?}", report.models));
        assert_eq!(
            priced_row.cost.map(|c| c.to_string()),
            Some("18".to_owned())
        );
        let unpriced_row = report
            .models
            .iter()
            .find(|row| row.model == "grok-unknown")
            .unwrap_or_else(|| panic!("unpriced row dropped"));
        assert_eq!(unpriced_row.cost, None);
        assert_eq!(unpriced_row.events, 2);
    }

    #[test]
    fn consumed_cache_class_without_a_rate_also_names_the_model() {
        let mut table = RateTable::default();
        table.insert(
            "test",
            "no-cache-rate",
            ModelRates {
                input: Usd::parse_rate_per_mtok("1").unwrap(),
                output: Usd::parse_rate_per_mtok("2").unwrap(),
                cache_read: None,
                cache_write: None,
                tiers: Vec::new(),
            },
        );
        let mut usage_event = event(
            ts_utc(2026, 10, 13, 1, 0),
            "test",
            "no-cache-rate",
            1_000,
            1_000,
        );
        usage_event.cache_read_tokens = Some(500);
        let usage = RecordedUsage {
            events: vec![usage_event],
            unscanned_records: 0,
        };
        let report = CostEngine::new(table)
            .total(&all_history(), ts_utc(2026, 10, 13, 12, 0), "UTC", &usage)
            .unwrap();
        match &report.total.spend {
            Spend::Unavailable { missing_pricing } => {
                assert_eq!(missing_pricing, &["test/no-cache-rate".to_owned()]);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn zero_tokens_in_an_unpriced_class_price_exactly() {
        let mut table = RateTable::default();
        table.insert(
            "openai",
            "gpt-no-cache-write",
            ModelRates {
                input: Usd::parse_rate_per_mtok("1").unwrap(),
                output: Usd::parse_rate_per_mtok("2").unwrap(),
                cache_read: None,
                cache_write: None,
                tiers: Vec::new(),
            },
        );
        let mut usage_event = event(
            ts_utc(2026, 10, 13, 1, 0),
            "openai",
            "gpt-no-cache-write",
            1_000_000,
            1_000_000,
        );
        usage_event.cache_read_tokens = Some(0);
        usage_event.cache_write_tokens = Some(0);
        let usage = RecordedUsage {
            events: vec![usage_event],
            unscanned_records: 0,
        };
        let report = CostEngine::new(table)
            .total(&all_history(), ts_utc(2026, 10, 13, 12, 0), "UTC", &usage)
            .unwrap();
        assert_eq!(
            report.total.spend,
            Spend::Exact(Usd::parse("3").unwrap()),
            "zero-token classes bill nothing even without a rate"
        );
        let row = report
            .models
            .iter()
            .find(|row| row.model == "gpt-no-cache-write")
            .unwrap_or_else(|| panic!("priced row dropped"));
        assert_eq!(row.cost.map(|c| c.to_string()), Some("3".to_owned()));
    }

    #[test]
    fn all_one_hour_cache_writes_price_exactly_without_a_cache_write_rate() {
        let mut table = RateTable::default();
        table.insert(
            "openai",
            "gpt-one-hour-writes",
            ModelRates {
                input: Usd::parse_rate_per_mtok("1").unwrap(),
                output: Usd::parse_rate_per_mtok("2").unwrap(),
                cache_read: None,
                cache_write: None,
                tiers: Vec::new(),
            },
        );
        let mut usage_event = event(
            ts_utc(2026, 10, 13, 1, 0),
            "openai",
            "gpt-one-hour-writes",
            1_000_000,
            0,
        );
        usage_event.cache_write_tokens = Some(100);
        usage_event.cache_write_1h_tokens = Some(100);
        let usage = RecordedUsage {
            events: vec![usage_event],
            unscanned_records: 0,
        };
        let report = CostEngine::new(table)
            .total(&all_history(), ts_utc(2026, 10, 13, 12, 0), "UTC", &usage)
            .unwrap();
        assert_eq!(
            report.total.spend,
            Spend::Exact(Usd::parse("1.0002").unwrap()),
            "the 1h remainder bills at double input; the empty 5m class bills nothing"
        );
    }

    #[test]
    fn negative_rates_are_rejected() {
        assert!(
            Usd::parse_rate_per_mtok("-5").is_err(),
            "-5 must be refused"
        );
        assert!(
            Usd::parse_rate_per_mtok("-0.5").is_err(),
            "-0.5 must be refused"
        );
        assert!(
            Usd::parse_rate_per_mtok("5").is_ok(),
            "a positive rate still parses"
        );
    }

    #[test]
    fn cache_class_tokens_price_exactly_when_rates_exist() {
        let mut usage_event = event(
            ts_utc(2026, 10, 13, 1, 0),
            "anthropic",
            "claude-sonnet-4-5",
            1_000_000,
            1_000_000,
        );
        usage_event.cache_read_tokens = Some(1_000_000);
        usage_event.cache_write_tokens = Some(1_000_000);
        let usage = RecordedUsage {
            events: vec![usage_event],
            unscanned_records: 0,
        };
        let report = total(&usage);
        match &report.total.spend {
            Spend::Exact(sum) => assert_eq!(
                sum.to_string(),
                "22.05",
                "3 + 15 + 0.3 cache read + 3.75 cache write"
            ),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn unscanned_records_mark_the_total_incomplete_without_erasing_spend() {
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "anthropic",
                "claude-sonnet-4-5",
                1_000_000,
                0,
            )],
            unscanned_records: 7,
        };
        let report = total(&usage);
        assert_eq!(
            report.total.coverage,
            ScanCoverage::Incomplete {
                unscanned_records: 7
            }
        );
        assert_eq!(report.total.spend, Spend::Exact(Usd::parse("3").unwrap()));
    }

    #[test]
    fn events_outside_the_period_are_excluded() {
        let usage = RecordedUsage {
            events: vec![
                event(
                    ts_utc(2026, 10, 13, 11, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    1_000_000,
                    0,
                ),
                event(
                    ts_utc(2026, 10, 11, 23, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    1_000_000,
                    0,
                ),
            ],
            unscanned_records: 0,
        };
        let now = ts_utc(2026, 10, 13, 12, 0);
        let rolling = bundled_engine()
            .total(&CostPeriod::rolling(1).unwrap(), now, "UTC", &usage)
            .unwrap();
        assert_eq!(rolling.total.spend, Spend::Exact(Usd::parse("3").unwrap()));
        let history = bundled_engine()
            .total(&all_history(), now, "UTC", &usage)
            .unwrap();
        assert_eq!(history.total.spend, Spend::Exact(Usd::parse("6").unwrap()));
    }

    #[test]
    fn period_report_serializes_with_exact_decimal_strings() {
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "anthropic",
                "claude-sonnet-4-5",
                100_000,
                100_000,
            )],
            unscanned_records: 3,
        };
        let report = total(&usage);
        let json = serde_json::to_string(&report).unwrap();
        assert!(
            json.contains("\"cost\":\"1.8\""),
            "costs must travel as exact strings, got: {json}"
        );
        assert!(json.contains("\"exact\":\"1.8\""), "got: {json}");
        assert!(
            json.contains("\"incomplete\":{\"unscanned_records\":3}"),
            "got: {json}"
        );
        let back: superai_usage::cost::PeriodReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }

    #[test]
    fn cost_arithmetic_overflow_is_an_error_not_a_wrong_number() {
        let mut table = RateTable::default();
        table.insert(
            "test",
            "huge",
            ModelRates {
                input: Usd::parse_rate_per_mtok("1e18").unwrap(),
                output: Usd::parse_rate_per_mtok("1e18").unwrap(),
                cache_read: None,
                cache_write: None,
                tiers: Vec::new(),
            },
        );
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "test",
                "huge",
                u64::MAX,
                0,
            )],
            unscanned_records: 0,
        };
        let err = CostEngine::new(table)
            .total(&all_history(), ts_utc(2026, 10, 13, 12, 0), "UTC", &usage)
            .unwrap_err();
        assert!(matches!(err, CostError::CostOverflow), "{err:?}");
    }

    #[test]
    fn a_rate_that_cannot_convert_per_token_exactly_is_reported() {
        let mut table = RateTable::default();
        table.insert(
            "test",
            "hand-edited",
            ModelRates {
                input: Usd::from_picos(1),
                output: Usd::ZERO,
                cache_read: None,
                cache_write: None,
                tiers: Vec::new(),
            },
        );
        let usage = RecordedUsage {
            events: vec![event(
                ts_utc(2026, 10, 13, 1, 0),
                "test",
                "hand-edited",
                1,
                0,
            )],
            unscanned_records: 0,
        };
        let err = CostEngine::new(table)
            .total(&all_history(), ts_utc(2026, 10, 13, 12, 0), "UTC", &usage)
            .unwrap_err();
        assert!(
            matches!(err, CostError::RateNotConvertible { ref provider, ref model } if provider == "test" && model == "hand-edited"),
            "{err:?}"
        );
    }

    #[test]
    fn model_rows_are_sorted_by_provider_then_model() {
        let usage = RecordedUsage {
            events: vec![
                event(ts_utc(2026, 10, 13, 1, 0), "openai", "gpt-5.1", 1, 1),
                event(
                    ts_utc(2026, 10, 13, 2, 0),
                    "anthropic",
                    "claude-opus-4-5",
                    1,
                    1,
                ),
                event(
                    ts_utc(2026, 10, 13, 3, 0),
                    "anthropic",
                    "claude-haiku-4-5",
                    1,
                    1,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        let keys: Vec<String> = report
            .models
            .iter()
            .map(|row| format!("{}/{}", row.provider, row.model))
            .collect();
        assert_eq!(
            keys,
            [
                "anthropic/claude-haiku-4-5",
                "anthropic/claude-opus-4-5",
                "openai/gpt-5.1"
            ]
        );
    }

    #[test]
    fn context_tier_boundary_uses_strict_prompt_size_including_cache_tokens() {
        let catalog = r#"{
          "anthropic": {
            "models": {
              "claude-tiered": {
                "cost": {
                  "input": 3,
                  "output": 15,
                  "cache_read": 0.3,
                  "cache_write": 3.75,
                  "tiers": [
                    {
                      "input": 6,
                      "output": 22.5,
                      "cache_read": 0.6,
                      "cache_write": 7.5,
                      "tier": { "type": "context", "size": 200000 }
                    }
                  ]
                }
              }
            }
          }
        }"#;
        let engine = CostEngine::new(RateTable::from_models_dev_json(catalog.as_bytes()).unwrap());
        let now = ts_utc(2026, 10, 13, 12, 0);

        let mut at_boundary = event(
            ts_utc(2026, 10, 13, 1, 0),
            "anthropic",
            "claude-tiered",
            100_000,
            100_000,
        );
        at_boundary.cache_read_tokens = Some(100_000);
        let report_at = engine
            .total(
                &all_history(),
                now,
                "UTC",
                &RecordedUsage {
                    events: vec![at_boundary],
                    unscanned_records: 0,
                },
            )
            .unwrap();
        match &report_at.total.spend {
            Spend::Exact(sum) => assert_eq!(
                sum.to_string(),
                "1.83",
                "prompt == 200000 bills at base: 0.3 + 0.03 + 1.5"
            ),
            other => panic!("expected Exact, got {other:?}"),
        }

        let mut above_boundary = event(
            ts_utc(2026, 10, 13, 2, 0),
            "anthropic",
            "claude-tiered",
            100_000,
            100_000,
        );
        above_boundary.cache_read_tokens = Some(100_001);
        let report_above = engine
            .total(
                &all_history(),
                now,
                "UTC",
                &RecordedUsage {
                    events: vec![above_boundary],
                    unscanned_records: 0,
                },
            )
            .unwrap();
        match &report_above.total.spend {
            Spend::Exact(sum) => assert_eq!(
                sum.to_string(),
                "2.9100006",
                "prompt == 200001 bills whole request at tier: 0.6 + 0.0600006 + 2.25"
            ),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn multiple_context_tiers_pick_base_first_and_second_across_thresholds() {
        let catalog = r#"{
          "test": {
            "models": {
              "multi-tier": {
                "cost": {
                  "input": 1,
                  "output": 2,
                  "tiers": [
                    { "input": 5, "output": 10, "tier": { "type": "context", "size": 256000 } },
                    { "input": 2, "output": 4, "tier": { "type": "context", "size": 32000 } }
                  ]
                }
              }
            }
          }
        }"#;
        let engine = CostEngine::new(RateTable::from_models_dev_json(catalog.as_bytes()).unwrap());
        let now = ts_utc(2026, 10, 13, 12, 0);

        for (input, expected) in [(32_000, "0.034"), (100_000, "0.204"), (300_000, "1.51")] {
            let report = engine
                .total(
                    &all_history(),
                    now,
                    "UTC",
                    &RecordedUsage {
                        events: vec![event(
                            ts_utc(2026, 10, 13, 1, 0),
                            "test",
                            "multi-tier",
                            input,
                            1_000,
                        )],
                        unscanned_records: 0,
                    },
                )
                .unwrap();
            match &report.total.spend {
                Spend::Exact(sum) => assert_eq!(sum.to_string(), expected, "input={input}"),
                other => panic!("input={input}: expected Exact, got {other:?}"),
            }
        }
    }

    #[test]
    fn tier_omitting_cache_write_bills_cache_writes_at_base_rate() {
        let catalog = r#"{
          "anthropic": {
            "models": {
              "partial-tier": {
                "cost": {
                  "input": 3,
                  "output": 15,
                  "cache_read": 0.3,
                  "cache_write": 3.75,
                  "tiers": [
                    {
                      "input": 6,
                      "output": 22.5,
                      "cache_read": 0.6,
                      "tier": { "type": "context", "size": 100000 }
                    }
                  ]
                }
              }
            }
          }
        }"#;
        let engine = CostEngine::new(RateTable::from_models_dev_json(catalog.as_bytes()).unwrap());
        let mut usage_event = event(
            ts_utc(2026, 10, 13, 1, 0),
            "anthropic",
            "partial-tier",
            100_000,
            0,
        );
        usage_event.cache_write_tokens = Some(100_000);
        let report = engine
            .total(
                &all_history(),
                ts_utc(2026, 10, 13, 12, 0),
                "UTC",
                &RecordedUsage {
                    events: vec![usage_event],
                    unscanned_records: 0,
                },
            )
            .unwrap();
        match &report.total.spend {
            Spend::Exact(sum) => assert_eq!(
                sum.to_string(),
                "0.975",
                "input at tier 6 (0.6) + cache_write at base 3.75 (0.375)"
            ),
            other => panic!("expected Exact, got {other:?}"),
        }
    }

    #[test]
    fn non_context_and_zero_size_tiers_leave_model_at_base_rate() {
        let catalog = r#"{
          "test": {
            "models": {
              "ignored-tiers": {
                "cost": {
                  "input": 1,
                  "output": 2,
                  "tiers": [
                    { "input": 10, "output": 20, "tier": { "type": "time", "size": 1000 } },
                    { "input": 10, "output": 20, "tier": { "type": "context", "size": 0 } }
                  ]
                }
              }
            }
          }
        }"#;
        let engine = CostEngine::new(RateTable::from_models_dev_json(catalog.as_bytes()).unwrap());
        let report = engine
            .total(
                &all_history(),
                ts_utc(2026, 10, 13, 12, 0),
                "UTC",
                &RecordedUsage {
                    events: vec![event(
                        ts_utc(2026, 10, 13, 1, 0),
                        "test",
                        "ignored-tiers",
                        1_000_000,
                        0,
                    )],
                    unscanned_records: 0,
                },
            )
            .unwrap();
        assert_eq!(report.total.spend, Spend::Exact(Usd::parse("1").unwrap()));
    }

    #[test]
    fn over_precise_tier_rate_marks_model_unavailable_in_period_report() {
        let catalog = r#"{
          "test": {
            "models": {
              "too-precise": {
                "cost": {
                  "input": 1,
                  "output": 2,
                  "tiers": [
                    { "input": 0.12345678, "output": 4, "tier": { "type": "context", "size": 100000 } }
                  ]
                }
              }
            }
          }
        }"#;
        let table = RateTable::from_models_dev_json(catalog.as_bytes()).unwrap();
        assert!(table.lookup("test", "too-precise").is_none());
        let report = CostEngine::new(table)
            .total(
                &all_history(),
                ts_utc(2026, 10, 13, 12, 0),
                "UTC",
                &RecordedUsage {
                    events: vec![event(
                        ts_utc(2026, 10, 13, 1, 0),
                        "test",
                        "too-precise",
                        500,
                        500,
                    )],
                    unscanned_records: 0,
                },
            )
            .unwrap();
        match &report.total.spend {
            Spend::Unavailable { missing_pricing } => {
                assert_eq!(missing_pricing, &["test/too-precise".to_owned()]);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn sessions_group_tokens_and_exact_costs_most_recent_first_and_sum_to_total() {
        let usage = RecordedUsage {
            events: vec![
                session_event(
                    ts_utc(2026, 10, 13, 9, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-a"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 11, 0),
                    "openai",
                    "gpt-5-mini",
                    Some("sess-b"),
                    100_000,
                    100_000,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-a"),
                    0,
                    1_000_000,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        assert_eq!(report.sessions.len(), 2);

        let first = &report.sessions[0];
        assert_eq!(first.session_id.as_deref(), Some("sess-b"));
        assert_eq!(first.last_event_at, ts_utc(2026, 10, 13, 11, 0));
        assert_eq!(first.input_tokens, 100_000);
        assert_eq!(first.output_tokens, 100_000);
        assert_eq!(first.events, 1);
        assert_eq!(first.cost, Some(Usd::parse("0.225").unwrap()));

        let second = &report.sessions[1];
        assert_eq!(second.session_id.as_deref(), Some("sess-a"));
        assert_eq!(second.last_event_at, ts_utc(2026, 10, 13, 10, 0));
        assert_eq!(second.input_tokens, 1_000_000);
        assert_eq!(second.output_tokens, 1_000_000);
        assert_eq!(second.events, 2);
        assert_eq!(second.cost, Some(Usd::parse("18").unwrap()));

        let summed = report
            .sessions
            .iter()
            .try_fold(Usd::ZERO, |acc, row| acc.checked_add(row.cost?))
            .unwrap_or_else(|| panic!("session costs must all be exact"));
        assert_eq!(report.total.spend, Spend::Exact(summed));
        assert_eq!(summed, Usd::parse("18.225").unwrap());
    }

    #[test]
    fn absent_session_ids_group_under_none_and_stay_in_totals() {
        let usage = RecordedUsage {
            events: vec![
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-a"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 9, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    None,
                    100_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 11, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    None,
                    200_000,
                    100_000,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        assert_eq!(report.sessions.len(), 2);

        let unknown = &report.sessions[0];
        assert_eq!(unknown.session_id, None);
        assert_eq!(unknown.last_event_at, ts_utc(2026, 10, 13, 11, 0));
        assert_eq!(unknown.input_tokens, 300_000);
        assert_eq!(unknown.output_tokens, 100_000);
        assert_eq!(unknown.events, 2);
        assert_eq!(unknown.cost, Some(Usd::parse("2.4").unwrap()));

        assert_eq!(report.sessions[1].session_id.as_deref(), Some("sess-a"));
        assert_eq!(report.total.spend, Spend::Exact(Usd::parse("5.4").unwrap()));
    }

    #[test]
    fn unpriced_event_clears_only_its_own_session_cost() {
        let usage = RecordedUsage {
            events: vec![
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-priced"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 11, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-mixed"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 11, 5),
                    "xai",
                    "grok-unknown",
                    Some("sess-mixed"),
                    500,
                    500,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        assert_eq!(report.sessions.len(), 2);
        assert_eq!(report.sessions[0].session_id.as_deref(), Some("sess-mixed"));
        assert_eq!(report.sessions[0].cost, None);
        assert_eq!(report.sessions[0].input_tokens, 1_000_500);
        assert_eq!(report.sessions[0].output_tokens, 500);
        assert_eq!(report.sessions[0].events, 2);

        assert_eq!(
            report.sessions[1].session_id.as_deref(),
            Some("sess-priced")
        );
        assert_eq!(report.sessions[1].cost, Some(Usd::parse("3").unwrap()));

        match &report.total.spend {
            Spend::Unavailable { missing_pricing } => {
                assert_eq!(missing_pricing, &["xai/grok-unknown".to_owned()]);
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn out_of_period_events_stay_out_of_models_and_sessions_and_ties_sort_by_id() {
        let usage = RecordedUsage {
            events: vec![
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-b"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    Some("sess-a"),
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    None,
                    1_000_000,
                    0,
                ),
                session_event(
                    ts_utc(2026, 10, 11, 23, 0),
                    "openai",
                    "gpt-5.1",
                    Some("sess-old"),
                    1_000_000,
                    0,
                ),
            ],
            unscanned_records: 0,
        };
        let now = ts_utc(2026, 10, 13, 12, 0);
        let report = bundled_engine()
            .total(&CostPeriod::rolling(1).unwrap(), now, "UTC", &usage)
            .unwrap();
        assert_eq!(report.models.len(), 1);
        assert_eq!(report.models[0].provider, "anthropic");
        let ids: Vec<Option<&str>> = report
            .sessions
            .iter()
            .map(|row| row.session_id.as_deref())
            .collect();
        assert_eq!(ids, vec![None, Some("sess-a"), Some("sess-b")]);
    }

    #[test]
    fn aliased_model_ids_resolve_to_the_same_rate_and_preserve_recorded_id() {
        let usage = RecordedUsage {
            events: vec![
                event(
                    ts_utc(2026, 10, 13, 9, 0),
                    "anthropic",
                    "claude-sonnet-4-5",
                    1_000_000,
                    0,
                ),
                event(
                    ts_utc(2026, 10, 13, 10, 0),
                    "anthropic",
                    "claude-sonnet-4-5-20250929",
                    1_000_000,
                    0,
                ),
            ],
            unscanned_records: 0,
        };
        let report = total(&usage);
        assert_eq!(report.total.spend, Spend::Exact(Usd::parse("6").unwrap()));
        assert_eq!(report.models.len(), 2);
        assert_eq!(report.models[0].model, "claude-sonnet-4-5");
        assert_eq!(report.models[0].cost, Some(Usd::parse("3").unwrap()));
        assert_eq!(report.models[1].model, "claude-sonnet-4-5-20250929");
        assert_eq!(report.models[1].cost, Some(Usd::parse("3").unwrap()));
    }
}
