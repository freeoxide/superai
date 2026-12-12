//! Poller tests (USG-09): parse-level fixtures per provider, loopback
//! transport behavior under the `PRV-07` bounds, redaction, the `MiniMax` host
//! policy, the `ClinePass` session-file mode, and the structural
//! no-background-polling rule. Zero live upstream calls: every HTTP exchange
//! goes to a loopback listener serving canned bytes.

mod common;

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use superai_usage::poller::{
    CodexPlanSession, GeminiPlanSession, PollError, PollLimits, PollSecret, ProviderUsageSnapshot,
    clinepass_providers_path, clinepass_session, codex_session, gemini_creds_path, gemini_session,
    parse_clinepass_limits, parse_codex_usage, parse_deepseek_balance, parse_factory_limits,
    parse_gemini_quota, parse_kilo_credits, parse_minimax_remains, parse_mistral_credits,
    parse_openrouter_responses, parse_warp_graphql, parse_zed_billing, poll_clinepass,
    poll_codex_plan, poll_factory, poll_gemini_plan, poll_warp, poll_zed,
    validate_minimax_endpoint_override,
};
use superai_usage::window::LaneReading;

use rusqlite as _;
use serde as _;
use superai_core as _;
use thiserror as _;
use ureq as _;

#[cfg(test)]
mod tests {
    #![expect(
        clippy::assertions_on_result_states,
        reason = "explicit Ok/Err checks in tests"
    )]
    use super::*;

    const SENTINEL: &str = "sk-superai-test-sentinel-12345-fake";

    fn instant(iso: &str) -> jiff::Timestamp {
        iso.parse()
            .unwrap_or_else(|e| panic!("test instant {iso} rejected: {e}"))
    }

    fn limits() -> PollLimits {
        PollLimits::new(Duration::from_secs(5), 1_048_576)
            .unwrap_or_else(|e| panic!("valid limits refused: {e:?}"))
    }

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/usage-providers")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("fixture {}: {e}", path.display()))
    }

    fn used_percent_of(reading: &LaneReading) -> f64 {
        reading
            .used_percent()
            .unwrap_or_else(|| panic!("lane {reading:?} reported no usage"))
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn http_response(status_line: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut response = format!("HTTP/1.1 {status_line}\r\n");
        for (name, value) in headers {
            write!(response, "{name}: {value}\r\n")
                .unwrap_or_else(|e| panic!("render header: {e}"));
        }
        write!(response, "Content-Length: {}\r\n\r\n{body}", body.len())
            .unwrap_or_else(|e| panic!("render response: {e}"));
        response
    }

    fn ok_json(body: &str) -> String {
        http_response("200 OK", &[("Content-Type", "application/json")], body)
    }

    struct Served {
        endpoint: String,
        request: mpsc::Receiver<String>,
    }

    fn content_length_of(headers: &str) -> usize {
        headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0)
    }

    fn request_complete(received: &[u8]) -> bool {
        let text = String::from_utf8_lossy(received).into_owned();
        text.find("\r\n\r\n").is_some_and(|header_end| {
            received.len()
                >= header_end + 4 + content_length_of(text.get(..header_end).unwrap_or_default())
        })
    }

    /// Bind a loopback listener that serves exactly one exchange and reports
    /// the raw request bytes back to the test.
    fn serve_once(response: String) -> Served {
        let listener =
            TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("loopback bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("loopback addr: {e}"));
        let (tx, rx) = mpsc::channel();
        let endpoint = format!("http://{addr}/api/v1/users/me/plan/usage-limits");
        std::thread::spawn(move || {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) => panic!("loopback accept: {e}"),
            };
            let mut received = Vec::new();
            let mut buf = [0u8; 8192];
            // Read headers plus any Content-Length body, then answer.
            while !request_complete(&received) {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => received.extend_from_slice(buf.get(..n).unwrap_or_default()),
                }
            }
            tx.send(String::from_utf8_lossy(&received).into_owned())
                .unwrap_or_else(|e| panic!("report request: {e}"));
            stream
                .write_all(response.as_bytes())
                .unwrap_or_else(|e| panic!("loopback write: {e}"));
            stream
                .flush()
                .unwrap_or_else(|e| panic!("loopback flush: {e}"));
        });
        Served {
            endpoint,
            request: rx,
        }
    }

    /// Accept one connection and never answer; the poll must hit its timeout.
    fn serve_silence() -> String {
        let listener =
            TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("loopback bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("loopback addr: {e}"));
        let endpoint = format!("http://{addr}/api/v1/users/me/plan/usage-limits");
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            // Park while holding the accepted socket so it never answers; the
            // poller's global timeout is the only way out.
            let _held = stream;
            std::thread::park();
        });
        endpoint
    }

    #[test]
    fn clinepass_limits_map_their_three_windows_raw() {
        let snapshot = parse_clinepass_limits(&fixture("clinepass-limits.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert_eq!(snapshot.provider, "cline-pass");
        assert!(close(used_percent_of(&snapshot.primary), 42.5));
        assert!(close(used_percent_of(&snapshot.secondary), 17.25));
        assert!(close(used_percent_of(&snapshot.tertiary), 9.5));
        let LaneReading::Measured(monthly) = &snapshot.tertiary else {
            panic!("monthly lane missing");
        };
        assert_eq!(monthly.resets_at, None);
        assert_eq!(monthly.window_minutes, Some(30 * 24 * 60));
        let LaneReading::Measured(five_hour) = &snapshot.primary else {
            panic!("five-hour lane missing");
        };
        assert_eq!(five_hour.resets_at, Some(instant("2026-10-13T18:00:00Z")));
    }

    #[test]
    fn a_malformed_reset_stamp_is_a_parse_refusal() {
        // clinepass: resetsAt not a timestamp.
        assert!(
            parse_clinepass_limits(
                r#"{"success": true, "data": {"limits": [
                {"type": "five_hour", "percentUsed": 1.0, "resetsAt": "next tuesday"}
            ]}}"#
            )
            .is_err()
        );
        // warp: nextRefreshTime not a timestamp.
        assert!(
            parse_warp_graphql(
                r#"{"data": {"user": {"user": {"requestLimitInfo": {
                "isUnlimited": false, "nextRefreshTime": "whenever",
                "requestLimit": 10, "requestsUsedSinceLastRefresh": 1
            }}}}}"#
            )
            .is_err()
        );
        // factory: epoch below the seconds range is refused, not dropped.
        assert!(
            parse_factory_limits(
                r#"{"limits": {"standard": {"fiveHour":
                {"usedPercent": 1.0, "windowEnd": 123}}}}"#
            )
            .is_err()
        );
        // factory: windowEnd neither timestamp nor epoch.
        assert!(
            parse_factory_limits(
                r#"{"limits": {"standard": {"fiveHour":
                {"usedPercent": 1.0, "windowEnd": true}}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn clinepass_limits_keep_over_quota_raw_and_absent_windows_unavailable() {
        let body = r#"{"success": true, "data": {"limits": [
            {"type": "five_hour", "percentUsed": 137.5},
            {"type": "unknown_lanes_are_ignored", "percentUsed": 1.0}
        ]}}"#;
        let snapshot =
            parse_clinepass_limits(body).unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 137.5));
        assert_eq!(snapshot.secondary, LaneReading::Unavailable);
        assert_eq!(snapshot.tertiary, LaneReading::Unavailable);
        assert!(parse_clinepass_limits(r#"{"success": false}"#).is_err());
        assert!(parse_clinepass_limits(r#"{"data": {}}"#).is_err());
    }

    #[test]
    fn deepseek_balance_prefers_usd_and_splits_granted_from_paid() {
        let snapshot = parse_deepseek_balance(&fixture("deepseek-balance.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        let balance = snapshot.balance.expect("balance lane missing");
        assert_eq!(balance.currency, "USD");
        assert!(close(balance.available, 12.5));
        assert!(balance.granted.is_some_and(|granted| close(granted, 2.5)));
        assert!(balance.paid.is_some_and(|paid| close(paid, 10.0)));
        assert_eq!(snapshot.primary, LaneReading::Unavailable);
    }

    #[test]
    fn openrouter_key_and_credits_compose_window_and_balance() {
        let key = fixture("openrouter-key.json");
        let credits = fixture("openrouter-credits.json");
        let snapshot = parse_openrouter_responses(&key, Some(&credits))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 0.125));
        let balance = snapshot.balance.expect("balance lane missing");
        assert!(close(balance.available, 1.9));

        // Without the cap the same key reports spend, not a quota window.
        let uncapped = key.replace("\"limit\": 10.0", "\"limit\": null");
        let snapshot = parse_openrouter_responses(&uncapped, None)
            .unwrap_or_else(|e| panic!("uncapped key rejected: {e}"));
        assert_eq!(snapshot.primary, LaneReading::Unavailable);
        let cost = snapshot.cost.expect("cost lane missing");
        assert!(close(cost.used, 0.012));
        assert_eq!(cost.period, "api key this month");
    }

    #[test]
    fn zed_billing_maps_predictions_and_token_spend() {
        let snapshot = parse_zed_billing(&fixture("zed-billing.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 24.0));
        let cost = snapshot.cost.expect("cost lane missing");
        assert!(close(cost.used, 12.34));
        assert!(cost.limit.is_some_and(|limit| close(limit, 50.0)));
        assert_eq!(cost.currency, "USD");

        let unlimited =
            r#"{"plan": "pro", "current_usage": {"edit_predictions": {"used": 3, "limit": null}}}"#;
        let snapshot =
            parse_zed_billing(unlimited).unwrap_or_else(|e| panic!("unlimited rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 0.0));
        assert_eq!(
            snapshot
                .primary
                .window()
                .and_then(|w| w.reset_description.as_deref()),
            Some("Unlimited")
        );
    }

    #[test]
    fn warp_graphql_maps_credits_and_addon_grants() {
        let snapshot = parse_warp_graphql(&fixture("warp-graphql.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 25.0));
        assert_eq!(
            snapshot.primary.window().and_then(|w| w.resets_at),
            Some(instant("2026-11-01T00:00:00Z"))
        );
        assert!(close(used_percent_of(&snapshot.secondary), 40.0));
    }

    #[test]
    fn warp_graphql_grant_overflow_and_underflow_are_parse_errors() {
        let overflow = serde_json::json!({
            "data": { "user": { "user": {
                "requestLimitInfo": { "isUnlimited": false, "requestLimit": 500, "requestsUsedSinceLastRefresh": 125 },
                "bonusGrants": [
                    { "requestCreditsGranted": i64::MAX, "requestCreditsRemaining": 0 },
                    { "requestCreditsGranted": i64::MAX, "requestCreditsRemaining": 0 }
                ]
            } } }
        })
        .to_string();
        assert!(
            parse_warp_graphql(&overflow).is_err(),
            "two maximal grants must error, not wrap"
        );

        let underflow = serde_json::json!({
            "data": { "user": { "user": {
                "requestLimitInfo": { "isUnlimited": false, "requestLimit": 500, "requestsUsedSinceLastRefresh": 125 },
                "bonusGrants": [
                    { "requestCreditsGranted": 10, "requestCreditsRemaining": 11 }
                ]
            } } }
        })
        .to_string();
        assert!(
            parse_warp_graphql(&underflow).is_err(),
            "remaining above granted is a parse error"
        );
    }

    #[test]
    fn factory_limits_treat_a_null_window_as_unavailable() {
        let body = serde_json::json!({
            "limits": { "standard": {
                "fiveHour": { "usedPercent": 10 },
                "weekly": { "usedPercent": 20 },
                "monthly": null
            } }
        })
        .to_string();
        let snapshot = parse_factory_limits(&body)
            .unwrap_or_else(|e| panic!("null monthly window must not fail the poll: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 10.0));
        assert!(close(used_percent_of(&snapshot.secondary), 20.0));
        assert_eq!(snapshot.tertiary, LaneReading::Unavailable);
    }

    #[test]
    fn factory_limits_map_standard_core_and_extra_balance() {
        let snapshot = parse_factory_limits(&fixture("factory-limits.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 15.5));
        assert!(close(used_percent_of(&snapshot.secondary), 42.0));
        assert!(close(used_percent_of(&snapshot.tertiary), 7.25));
        // The whole core pool renders once any of its windows carries data;
        // provider-reported zeros stay real zeros.
        assert_eq!(snapshot.extras.len(), 3);
        assert_eq!(snapshot.extras[0].id, "factory-core-fiveHour");
        assert!(close(used_percent_of(&snapshot.extras[0].reading), 3.0));
        assert!(close(used_percent_of(&snapshot.extras[1].reading), 0.0));
        let balance = snapshot.balance.expect("balance lane missing");
        assert!(close(balance.available, 15.0));
        let LaneReading::Measured(weekly) = &snapshot.secondary else {
            panic!("weekly lane missing");
        };
        assert_eq!(
            weekly.resets_at.map(|at| at.to_string()),
            Some("2025-10-19T02:40:00Z".to_owned()),
            "epoch seconds windowEnd must parse into a typed instant"
        );
        let LaneReading::Measured(monthly) = &snapshot.tertiary else {
            panic!("monthly lane missing");
        };
        assert_eq!(
            monthly.reset_description.as_deref(),
            Some("resets in 3600s")
        );
    }

    #[test]
    fn kilo_credits_sum_micro_usd_blocks() {
        let snapshot = parse_kilo_credits(&fixture("kilo-credits.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        let LaneReading::Measured(window) = &snapshot.primary else {
            panic!("credits lane missing");
        };
        assert!(close(window.used_percent, 100.0 * 1.0 / 7.5));
        assert_eq!(
            window.reset_description.as_deref(),
            Some("1.00 / 7.50 credits")
        );
    }

    #[test]
    fn minimax_remains_map_first_model_and_named_extras() {
        let snapshot = parse_minimax_remains(&fixture("minimax-remains.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 75.0));
        let LaneReading::Measured(window) = &snapshot.primary else {
            panic!("primary lane missing");
        };
        assert_eq!(window.window_minutes, Some(606));
        assert!(window.resets_at.is_some());
        assert_eq!(snapshot.extras.len(), 1);
        assert_eq!(snapshot.extras[0].id, "video");
        assert!(close(used_percent_of(&snapshot.extras[0].reading), 50.0));
        assert!(parse_minimax_remains(r#"{"data": {"model_remains": []}}"#).is_err());
    }

    #[test]
    fn minimax_nonzero_base_resp_status_is_an_error_before_any_lane_parsing() {
        // The frozen contract spells these keys snake_case
        // (MiniMaxUsageFetcher.swift CodingKeys: base_resp/status_code),
        // and the status check must fire on that wire shape.
        for body in [
            r#"{"base_resp": {"status_code": 1004, "status_msg": "invalid api key"}, "data": {"model_remains": []}}"#,
            r#"{"data": {"base_resp": {"status_code": 5, "status_msg": ""}, "model_remains": []}}"#,
        ] {
            let error = parse_minimax_remains(body)
                .err()
                .unwrap_or_else(|| panic!("non-zero base_resp status accepted: {body}"));
            assert!(
                format!("{error}").contains("non-zero status"),
                "{body}: {error}"
            );
        }
        // A zero status in either placement must not trip the check.
        assert!(
            parse_minimax_remains(
                r#"{"base_resp": {"status_code": 0}, "data": {"model_remains": [
                    {"model_name": "m", "current_interval_remaining_percent": 50.0}]}}"#
            )
            .is_ok()
        );
    }

    #[test]
    fn mistral_credits_report_available_and_keep_lanes_provider_only() {
        let snapshot = parse_mistral_credits(&fixture("mistral-credits.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        let balance = snapshot.balance.expect("balance lane missing");
        assert!(close(balance.available, 13.75));
        assert_eq!(balance.currency, "EUR");
        assert_eq!(snapshot.primary, LaneReading::ProviderOnly);
        assert_eq!(snapshot.secondary, LaneReading::Unavailable);
    }

    #[test]
    fn codex_usage_maps_both_windows_raw_and_leaves_absent_secondary_unavailable() {
        let snapshot = parse_codex_usage(&fixture("codex-usage.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert_eq!(snapshot.provider, "codex");
        let LaneReading::Measured(primary) = &snapshot.primary else {
            panic!("primary lane missing");
        };
        assert!(close(primary.used_percent, 42.5));
        assert_eq!(primary.window_minutes, Some(300));
        assert_eq!(primary.resets_at, Some(instant("2025-10-13T18:00:00Z")));
        assert_eq!(
            primary.reset_description.as_deref(),
            Some("resets in 5400s")
        );

        let LaneReading::Measured(secondary) = &snapshot.secondary else {
            panic!("secondary lane missing");
        };
        assert!(close(secondary.used_percent, 17.25));
        assert_eq!(secondary.window_minutes, Some(10080));
        assert_eq!(secondary.resets_at, Some(instant("2025-10-19T02:40:00Z")));
        assert_eq!(
            secondary.reset_description.as_deref(),
            Some("resets in 432000s")
        );
        assert_eq!(snapshot.tertiary, LaneReading::Unavailable);
        assert!(snapshot.extras.is_empty());
        assert!(snapshot.cost.is_none());
        assert!(snapshot.balance.is_none());

        // Primary-only reply keeps over-quota raw and leaves secondary unavailable,
        // never fabricating a zero lane.
        let primary_only = r#"{"rate_limit": {"primary_window": {
            "used_percent": 128.5,
            "limit_window_seconds": 0,
            "reset_at": 0,
            "reset_after_seconds": 0
        }}}"#;
        let snapshot = parse_codex_usage(primary_only)
            .unwrap_or_else(|e| panic!("primary-only rejected: {e}"));
        let LaneReading::Measured(primary) = &snapshot.primary else {
            panic!("primary lane missing");
        };
        assert!(close(primary.used_percent, 128.5));
        assert_eq!(primary.window_minutes, None);
        assert_eq!(primary.resets_at, None);
        assert_eq!(primary.reset_description, None);
        assert_eq!(snapshot.secondary, LaneReading::Unavailable);
        assert_eq!(snapshot.tertiary, LaneReading::Unavailable);

        let null_secondary = r#"{"rate_limit": {
            "primary_window": {"used_percent": 12.0, "reset_at": null},
            "secondary_window": null
        }}"#;
        let snapshot = parse_codex_usage(null_secondary)
            .unwrap_or_else(|e| panic!("null-secondary rejected: {e}"));
        assert!(close(used_percent_of(&snapshot.primary), 12.0));
        assert_eq!(snapshot.secondary, LaneReading::Unavailable);

        for empty_limits in [
            r#"{"plan_type": "free", "rate_limit": null}"#,
            r#"{"plan_type": "free"}"#,
        ] {
            let snapshot = parse_codex_usage(empty_limits)
                .unwrap_or_else(|e| panic!("absent/null rate_limit rejected: {e}"));
            assert_eq!(snapshot.primary, LaneReading::Unavailable);
            assert_eq!(snapshot.secondary, LaneReading::Unavailable);
            assert_eq!(snapshot.tertiary, LaneReading::Unavailable);
        }

        for malformed in [
            r#"{"rate_limit": "bad"}"#,
            r#"{"rate_limit": {"primary_window": {}}}"#,
            r#"{"rate_limit": {"primary_window": "bad"}}"#,
            r#"{"rate_limit": {"secondary_window": {"used_percent": "bad"}}}"#,
            r#"{"rate_limit": {"primary_window": {"used_percent": 10.0, "reset_at": "2025-10-13T18:00:00Z"}}}"#,
            r#"{"rate_limit": {"primary_window": {"used_percent": 10.0, "reset_at": true}}}"#,
            r#"{"rate_limit": {"primary_window": {"used_percent": 10.0, "reset_at": -5}}}"#,
            r#"{"rate_limit": {"primary_window": {"used_percent": 10.0, "limit_window_seconds": "5h"}}}"#,
            r#"{"rate_limit": {"primary_window": {"used_percent": 10.0, "reset_after_seconds": true}}}"#,
        ] {
            let error = parse_codex_usage(malformed)
                .expect_err(&format!("malformed codex window accepted: {malformed}"));
            assert!(
                matches!(error, PollError::Parse { .. }),
                "{malformed}: {error:?}"
            );
        }
    }

    #[test]
    fn gemini_quota_maps_buckets_skips_vertex_and_deduplicates() {
        let snapshot = parse_gemini_quota(&fixture("gemini-quota.json"))
            .unwrap_or_else(|e| panic!("fixture rejected: {e}"));
        assert_eq!(snapshot.provider, "gemini");
        // Highest-used non-vertex bucket is gemini-2.5-pro (1 - 0.65 = 35%).
        let LaneReading::Measured(primary) = &snapshot.primary else {
            panic!("primary lane missing");
        };
        assert!(close(primary.used_percent, 35.0));
        assert_eq!(primary.window_minutes, None);
        assert_eq!(primary.resets_at, Some(instant("2026-10-14T00:00:00Z")));
        assert_eq!(snapshot.secondary, LaneReading::Unavailable);
        assert_eq!(snapshot.tertiary, LaneReading::Unavailable);
        assert_eq!(snapshot.extras.len(), 2);
        assert_eq!(snapshot.extras[0].id, "gemini-2.5-flash");
        assert!(close(used_percent_of(&snapshot.extras[0].reading), 10.0));
        assert_eq!(snapshot.extras[1].id, "gemini-2.5-pro");
        assert!(close(used_percent_of(&snapshot.extras[1].reading), 35.0));

        // Duplicate model ids keep the first measured bucket; null remainingFraction and empty buckets stay unavailable.
        let dedup = r#"{"buckets": [
            {"modelId": "gemini-2.5-pro", "remainingFraction": null},
            {"modelId": "gemini-2.5-pro", "remainingFraction": 0.4, "resetTime": ""},
            {"modelId": "gemini-2.5-pro", "remainingFraction": 0.9}
        ]}"#;
        let snapshot = parse_gemini_quota(dedup).unwrap_or_else(|e| panic!("dedup rejected: {e}"));
        assert_eq!(snapshot.extras.len(), 1);
        assert!(close(used_percent_of(&snapshot.extras[0].reading), 60.0));
        assert!(close(used_percent_of(&snapshot.primary), 60.0));

        let empty = parse_gemini_quota(r#"{"buckets": []}"#)
            .unwrap_or_else(|e| panic!("empty buckets rejected: {e}"));
        assert_eq!(empty.primary, LaneReading::Unavailable);
        assert!(empty.extras.is_empty());

        for malformed in [
            r#"{"buckets": "bad"}"#,
            r#"{"buckets": ["not-an-object"]}"#,
            r#"{"buckets": [{"modelId": 123, "remainingFraction": 0.5}]}"#,
            r#"{"buckets": [{"modelId": "gemini-2.5-pro", "remainingFraction": "half"}]}"#,
            r#"{"buckets": [{"modelId": "gemini-2.5-pro", "remainingFraction": 0.5, "resetTime": "not-rfc3339"}]}"#,
            r#"{"buckets": [{"modelId": "gemini-2.5-pro", "remainingFraction": 0.5, "resetTime": 12345}]}"#,
        ] {
            let error = parse_gemini_quota(malformed)
                .expect_err(&format!("malformed gemini quota accepted: {malformed}"));
            assert!(
                matches!(error, PollError::Parse { .. }),
                "{malformed}: {error:?}"
            );
        }
    }

    #[test]
    fn every_parser_refuses_garbage() {
        let garbage = ["", "[]", "null", "{", "\"text\"", "{\"oops\": 1}"];
        for body in garbage {
            assert!(
                parse_clinepass_limits(body).is_err(),
                "clinepass took {body:?}"
            );
            assert!(
                parse_deepseek_balance(body).is_err(),
                "deepseek took {body:?}"
            );
            assert!(parse_gemini_quota(body).is_err(), "gemini took {body:?}");
            assert!(
                parse_openrouter_responses(body, None).is_err(),
                "openrouter took {body:?}"
            );
            assert!(parse_zed_billing(body).is_err(), "zed took {body:?}");
            assert!(parse_warp_graphql(body).is_err(), "warp took {body:?}");
            assert!(parse_kilo_credits(body).is_err(), "kilo took {body:?}");
            assert!(
                parse_minimax_remains(body).is_err(),
                "minimax took {body:?}"
            );
            assert!(
                parse_mistral_credits(body).is_err(),
                "mistral took {body:?}"
            );
        }
        // Factory and Codex degrade to all-unavailable snapshots when their
        // top-level limits object is absent, so their garbage bar tests
        // non-objects and malformed inner windows.
        for body in [
            "",
            "[]",
            "null",
            "{",
            "\"text\"",
            r#"{"rate_limit": "bad"}"#,
            r#"{"rate_limit": {"primary_window": {}}}"#,
        ] {
            assert!(parse_codex_usage(body).is_err(), "codex took {body:?}");
        }
        for body in [
            "",
            "[]",
            "null",
            "{",
            "\"text\"",
            r#"{"limits": {"standard": {"fiveHour": {}}}}"#,
            r#"{"limits": {"standard": {"weekly": {"usedPercent": "NaN-ish"}}}}"#,
        ] {
            assert!(parse_factory_limits(body).is_err(), "factory took {body:?}");
        }
    }

    #[test]
    fn clinepass_poll_sends_bearer_and_renders_a_snapshot() {
        let served = serve_once(ok_json(&fixture("clinepass-limits.json")));
        let snapshot = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .unwrap_or_else(|e| panic!("poll failed: {e}"));
        assert_eq!(snapshot.provider, "cline-pass");
        assert!(close(used_percent_of(&snapshot.primary), 42.5));
        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no request");
        // ureq lowercases header names on the wire; the value must survive.
        assert!(
            request.contains(&format!("authorization: Bearer {SENTINEL}")),
            "bearer header missing: {request}"
        );
        assert!(request.starts_with("GET /api/v1/users/me/plan/usage-limits"));
        let rendered = serde_json::to_string(&snapshot)
            .unwrap_or_else(|e| panic!("snapshot not serializable: {e}"));
        assert!(rendered.contains("\"provider\":\"cline-pass\""));
        assert!(!rendered.contains(SENTINEL));
    }

    /// Set in the child [`also_with_a_named_proxy`] spawns, so the child runs
    /// the test body again under a proxy-named environment.
    const NAMED_PROXY_CHILD: &str = "SUPERAI_TEST_NAMED_PROXY_CHILD";

    fn also_with_a_named_proxy(test: &'static str, proxy: &str) {
        if std::env::var_os(NAMED_PROXY_CHILD).is_some() {
            return;
        }
        let mut command = std::process::Command::new(
            std::env::current_exe().unwrap_or_else(|e| panic!("current exe: {e}")),
        );
        command.arg("--exact").arg(test).env(NAMED_PROXY_CHILD, "1");
        for name in ["NO_PROXY", "no_proxy"] {
            command.env_remove(name);
        }
        for name in [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ] {
            command.env(name, proxy);
        }
        let child = command
            .output()
            .unwrap_or_else(|e| panic!("spawn the named-proxy child: {e}"));
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("test result: ok. 1 passed"),
            "the named-proxy child failed or ran no test: {}{stdout}",
            String::from_utf8_lossy(&child.stderr)
        );
    }

    #[test]
    fn poller_dispatch_to_loopback_bypasses_a_named_proxy() {
        let proxy = serve_once(ok_json(&fixture("factory-limits.json")));
        let proxy_base = proxy
            .endpoint
            .split('/')
            .take(3)
            .collect::<Vec<_>>()
            .join("/");
        also_with_a_named_proxy(
            "tests::poller_dispatch_to_loopback_bypasses_a_named_proxy",
            &proxy_base,
        );

        let served = serve_once(ok_json(&fixture("factory-limits.json")));
        let snapshot = poll_factory(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .unwrap_or_else(|e| panic!("loopback poll failed: {e}"));
        assert_eq!(snapshot.provider, "factory");
        let received = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("loopback target never received the poll: {e}"));
        assert!(
            received.contains(&format!("authorization: Bearer {SENTINEL}")),
            "auth header must reach the loopback target directly"
        );
        assert!(
            proxy.request.try_recv().is_err(),
            "a loopback poll went to the named proxy"
        );
    }

    #[test]
    fn warp_poll_posts_graphql_with_bearer_and_warp_user_agent() {
        let served = serve_once(ok_json(&fixture("warp-graphql.json")));
        let endpoint = served.endpoint.replace(
            "/api/v1/users/me/plan/usage-limits",
            "/graphql/v2?op=GetRequestLimitInfo",
        );
        let snapshot = poll_warp(&endpoint, &PollSecret::new(SENTINEL), &limits())
            .unwrap_or_else(|e| panic!("poll failed: {e}"));
        assert_eq!(snapshot.provider, "warp");
        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no request");
        assert!(request.starts_with("POST /graphql/v2?op=GetRequestLimitInfo"));
        assert!(request.contains("user-agent: Warp/1.0"));
        assert!(request.contains(&format!("authorization: Bearer {SENTINEL}")));
        assert!(request.contains("GetRequestLimitInfo"));
    }

    #[test]
    fn zed_poll_sends_the_cookie_header_value_verbatim() {
        let served = serve_once(ok_json(&fixture("zed-billing.json")));
        let cookie_header = format!("zed.session={SENTINEL}; other=1");
        let snapshot = poll_zed(
            &served.endpoint,
            &PollSecret::new(&cookie_header),
            &limits(),
        )
        .unwrap_or_else(|e| panic!("poll failed: {e}"));
        assert_eq!(snapshot.provider, "zed");
        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no request");
        assert!(
            request.contains(&format!("cookie: {cookie_header}")),
            "the full Cookie header value must reach the wire verbatim: {request}"
        );
        let rendered = serde_json::to_string(&snapshot)
            .unwrap_or_else(|e| panic!("snapshot not serializable: {e}"));
        assert!(!rendered.contains(SENTINEL));
    }

    #[test]
    fn rejected_credentials_and_server_failures_are_typed_errors() {
        let served = serve_once(http_response("401 Unauthorized", &[], "{}"));
        let error = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .expect_err("401 must fail");
        assert!(
            matches!(error, PollError::Auth { status: 401 }),
            "got {error:?}"
        );

        let served = serve_once(http_response("429 Too Many Requests", &[], "{}"));
        let error = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .expect_err("429 must fail");
        assert!(matches!(error, PollError::RateLimited), "got {error:?}");

        let served = serve_once(http_response("503 Service Unavailable", &[], "{}"));
        let error = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .expect_err("503 must fail");
        assert!(
            matches!(error, PollError::Server { status: 503 }),
            "got {error:?}"
        );
    }

    #[test]
    fn redirects_are_refused_not_followed() {
        let served = serve_once(http_response(
            "302 Found",
            &[("Location", "https://evil.example.com/steal")],
            "",
        ));
        let error = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &limits())
            .expect_err("redirect must fail");
        assert!(matches!(error, PollError::Redirect { .. }), "got {error:?}");
        assert!(!format!("{error}").contains(SENTINEL));
    }

    #[test]
    fn oversized_responses_stop_at_the_cap() {
        let served = serve_once(ok_json(&"x".repeat(200)));
        let tight = PollLimits::new(Duration::from_secs(5), 64)
            .unwrap_or_else(|e| panic!("tight limits refused: {e:?}"));
        let error = poll_clinepass(&served.endpoint, &PollSecret::new(SENTINEL), &tight)
            .expect_err("oversized body must fail");
        assert!(
            matches!(error, PollError::Oversized { limit: 64 }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_silent_endpoint_hits_the_timeout_bound() {
        let endpoint = serve_silence();
        let one_second = PollLimits::new(Duration::from_secs(1), 1024)
            .unwrap_or_else(|e| panic!("timeout floor refused: {e:?}"));
        let started = std::time::Instant::now();
        let error = poll_clinepass(&endpoint, &PollSecret::new(SENTINEL), &one_second)
            .expect_err("silence must time out");
        assert!(matches!(error, PollError::Timeout), "got {error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "poll ran past its bound: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn non_loopback_http_and_broken_urls_fail_before_any_request() {
        for url in [
            "http://api.cline.bot/api/v1/users/me/plan/usage-limits",
            "ftp://api.cline.bot/api/v1/users/me/plan/usage-limits",
            "https://user:pw@api.cline.bot/api/v1/users/me/plan/usage-limits",
            "http://127.0.0.1.attacker.com/api/v1/users/me/plan/usage-limits",
        ] {
            let error = poll_clinepass(url, &PollSecret::new(SENTINEL), &limits())
                .expect_err("{url} must be refused");
            assert!(
                matches!(error, PollError::Invalid { .. }),
                "{url}: {error:?}"
            );
        }
    }

    #[test]
    fn an_empty_credential_is_refused_without_a_request() {
        let error = poll_clinepass(
            "https://api.cline.bot/api/v1/users/me/plan/usage-limits",
            &PollSecret::new("   "),
            &limits(),
        )
        .expect_err("empty credential must fail");
        assert!(
            matches!(error, PollError::MissingCredential),
            "got {error:?}"
        );
    }

    #[test]
    fn failure_renderings_never_carry_the_credential() {
        // The server answers 500 with a body echoing the Authorization header it
        // received; no error rendering may repeat body bytes.
        let listener =
            TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("loopback bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("loopback addr: {e}"));
        let endpoint = format!("http://{addr}/api/v1/users/me/plan/usage-limits");
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
            let leaked = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .map(str::to_owned)
                .unwrap_or_default();
            let body = format!("{{\"echo\": \"{leaked}\"}}");
            let response = http_response("500 Internal Server Error", &[], &body);
            drop(stream.write_all(response.as_bytes()));
        });
        let error = poll_clinepass(&endpoint, &PollSecret::new(SENTINEL), &limits())
            .expect_err("500 must fail");
        for rendering in [format!("{error}"), format!("{error:?}")] {
            assert!(!rendering.contains(SENTINEL), "leaked in {rendering}");
        }
    }

    #[test]
    fn minimax_policy_accepts_clean_https_and_refuses_everything_sketchy() {
        assert_eq!(
            validate_minimax_endpoint_override("platform.minimaxi.com", false)
                .unwrap_or_else(|e| panic!("bare host refused: {e}")),
            "https://platform.minimaxi.com"
        );
        assert_eq!(
            validate_minimax_endpoint_override("https://proxy.example.com:8443", false)
                .unwrap_or_else(|e| panic!("https host refused: {e}")),
            "https://proxy.example.com:8443"
        );
        for raw in [
            "http://platform.minimaxi.com",
            "https://user@platform.minimaxi.com",
            "https://user:pw@platform.minimaxi.com",
            "https://evil.example.com%2f.minimaxi.com",
            "https://evil.example.com%40.minimaxi.com",
            "https://evil%23.minimaxi.com",
            "https://[not-ipv6",
            "https://host:notaport",
            "   ",
        ] {
            let error = validate_minimax_endpoint_override(raw, false)
                .err()
                .unwrap_or_else(|| panic!("{raw} accepted"));
            assert!(format!("{error}").contains("refused"), "{raw}: {error}");
        }
    }

    #[test]
    fn minimax_strict_mode_accepts_only_minimax_owned_hosts() {
        assert!(validate_minimax_endpoint_override("www.minimax.io", true).is_ok());
        assert!(validate_minimax_endpoint_override("https://api.minimaxi.com", true).is_ok());
        assert!(validate_minimax_endpoint_override("https://proxy.example.com", true).is_err());
        // A real punycode subdomain stays MiniMax-owned; a confusable or
        // delimiter-laden host spelling must never pass the ownership check.
        assert!(
            validate_minimax_endpoint_override("xn--vil-gna.minimax.io", true).is_ok(),
            "punycode subdomains of a MiniMax domain are MiniMax-owned"
        );
        for raw in [
            "evil].minimax.io",
            "еvil.minimax.io",
            "https://еvil.minimaxi.com",
            "[::1]",
        ] {
            let error = validate_minimax_endpoint_override(raw, true)
                .err()
                .unwrap_or_else(|| panic!("{raw} passed strict mode"));
            assert!(format!("{error}").contains("refused"), "{raw}: {error}");
        }
        // The same charset rule holds outside strict mode: no delimiters,
        // no non-ASCII, while ordinary proxy hosts stay accepted.
        for raw in ["evil].example.com", "еvil.example.com", "under_score.io"] {
            assert!(
                validate_minimax_endpoint_override(raw, false).is_err(),
                "{raw} accepted"
            );
        }
        assert!(validate_minimax_endpoint_override("my-proxy.example.com", false).is_ok());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        common::temp_dir("poller", tag)
    }

    #[test]
    fn clinepass_providers_path_honors_clines_own_overrides() {
        let home = Path::new("/home/tester");
        assert_eq!(
            clinepass_providers_path(None, None, None, home),
            PathBuf::from("/home/tester/.cline/data/settings/providers.json")
        );
        assert_eq!(
            clinepass_providers_path(Some("/custom/providers.json"), Some("/ignored"), None, home),
            PathBuf::from("/custom/providers.json")
        );
        assert_eq!(
            clinepass_providers_path(None, Some("/data-dir"), None, home),
            PathBuf::from("/data-dir/settings/providers.json")
        );
        assert_eq!(
            clinepass_providers_path(None, None, Some("~/.cline"), home),
            PathBuf::from("/home/tester/.cline/data/settings/providers.json")
        );
        assert_eq!(
            clinepass_providers_path(Some("~/session.json"), None, None, home),
            PathBuf::from("/home/tester/session.json")
        );
        assert_eq!(
            clinepass_providers_path(Some("  "), None, None, home),
            PathBuf::from("/home/tester/.cline/data/settings/providers.json")
        );
    }

    #[test]
    fn clinepass_session_follows_clines_credential_precedence() {
        let dir = temp_dir("clinepass-precedence");
        let path = dir.join("providers.json");
        std::fs::write(&path, fixture("clinepass-providers.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));

        let session = clinepass_session(&path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");
        assert!(session.is_oauth());
        assert!(!format!("{session:?}").contains("raw-access-token"));

        // accessToken absent: settings.apiKey wins over auth.apiKey.
        std::fs::write(
            &path,
            r#"{"providers": {"cline": {"settings": {"apiKey": "sk-static", "auth": {"apiKey": "sk-auth"}}}}}"#,
        )
        .unwrap_or_else(|e| panic!("rewrite: {e}"));
        let session = clinepass_session(&path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");
        assert!(!session.is_oauth());

        // Both keys absent: auth.apiKey is the last resort.
        std::fs::write(
            &path,
            r#"{"providers": {"cline": {"settings": {"auth": {"apiKey": "sk-auth"}}}}}"#,
        )
        .unwrap_or_else(|e| panic!("rewrite: {e}"));
        assert!(
            clinepass_session(&path, 1_048_576)
                .unwrap_or_else(|e| panic!("session read failed: {e}"))
                .is_some()
        );

        // No cline entry, an unrelated provider only, or garbage: no session.
        for body in [
            "{}",
            "not json",
            r#"{"providers": {"other-provider": {"settings": {"apiKey": "sk-unrelated"}}}}"#,
            r#"{"providers": {"cline": {"settings": {}}}}"#,
        ] {
            std::fs::write(&path, body).unwrap_or_else(|e| panic!("rewrite: {e}"));
            assert!(
                clinepass_session(&path, 1_048_576)
                    .unwrap_or_else(|e| panic!("session read failed: {e}"))
                    .is_none(),
                "found a session in {body}"
            );
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn clinepass_session_read_leaves_the_file_untouched() {
        let dir = temp_dir("clinepass-readonly");
        let path = dir.join("providers.json");
        let original = fixture("clinepass-providers.json");
        std::fs::write(&path, &original).unwrap_or_else(|e| panic!("write fixture: {e}"));
        let before: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("list dir: {e}"))
            .map(|entry| entry.expect("dir entry").file_name())
            .collect();
        drop(clinepass_session(&path, 1_048_576));
        let after = std::fs::read(&path).unwrap_or_else(|e| panic!("re-read: {e}"));
        assert_eq!(after, original.as_bytes(), "session read mutated the file");
        let later: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("list dir: {e}"))
            .map(|entry| entry.expect("dir entry").file_name())
            .collect();
        assert_eq!(before, later, "session read created or removed files");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn clinepass_session_caps_runaway_files() {
        let dir = temp_dir("clinepass-cap");
        let path = dir.join("providers.json");
        std::fs::write(&path, "x".repeat(300)).unwrap_or_else(|e| panic!("write: {e}"));
        let error = clinepass_session(&path, 64).expect_err("oversized file must fail");
        assert!(
            matches!(error, PollError::Oversized { limit: 64 }),
            "got {error:?}"
        );
        assert!(
            clinepass_session(&dir.join("missing.json"), 64)
                .unwrap_or_else(|e| panic!("missing file errored: {e}"))
                .is_none()
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn clinepass_session_distinguishes_missing_from_other_stat_errors() {
        let dir = temp_dir("clinepass-stat-error");
        // Embedded NUL fails stat with InvalidInput on every platform:
        // it must propagate instead of reading as "no session".
        let error = clinepass_session(&dir.join("bad\0session.json"), 64)
            .expect_err("a non-NotFound stat error must propagate");
        assert!(
            matches!(error, PollError::Transport { .. }),
            "got {error:?}"
        );
        #[cfg(unix)]
        {
            let blocker = dir.join("blocker");
            std::fs::write(&blocker, "x").unwrap_or_else(|e| panic!("write blocker: {e}"));
            // Windows maps stat through a file to NotFound, so ENOTDIR
            // is only available as a check on Unix.
            let error = clinepass_session(&blocker.join("session.json"), 64)
                .expect_err("a non-NotFound stat error must propagate");
            assert!(
                matches!(error, PollError::Transport { .. }),
                "got {error:?}"
            );
        }
        assert!(
            clinepass_session(&dir.join("missing.json"), 64)
                .unwrap_or_else(|e| panic!("missing file errored: {e}"))
                .is_none(),
            "a missing session still reads as no session"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_fifo_is_refused_without_opening_it() {
        let dir = temp_dir("clinepass-fifo");
        let path = dir.join("providers.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap_or_else(|e| panic!("spawn mkfifo: {e}"));
        assert!(status.success(), "mkfifo(1) must exist to run this test");
        // Opening a FIFO with no writer wedges forever; the stat-first
        // refusal must answer before any open.
        let error = clinepass_session(&path, 64).expect_err("a FIFO must be refused");
        assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_providers_file_is_refused() {
        let dir = temp_dir("clinepass-symlink");
        let real = dir.join("real.json");
        std::fs::write(&real, fixture("clinepass-providers.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));
        let linked = dir.join("providers.json");
        std::os::unix::fs::symlink(&real, &linked).unwrap_or_else(|e| panic!("symlink: {e}"));
        let error = clinepass_session(&linked, 64).expect_err("a symlink must be refused");
        assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn codex_session_reads_chatgpt_tokens_and_refuses_missing_account_id() {
        let dir = temp_dir("codex-session");
        let path = dir.join("auth.json");
        std::fs::write(&path, fixture("codex-auth.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));

        let session = codex_session(&path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");
        let debug = format!("{session:?}");
        for sentinel in [
            "codex-access-token-sentinel-fake",
            "codex-account-id-sentinel-fake",
            "codex-refresh-token-sentinel-fake",
            "codex-id-token-sentinel-fake",
        ] {
            assert!(!debug.contains(sentinel), "leaked {sentinel} in {debug}");
        }

        // apikey mode, missing/empty access token, and unparsable files yield None.
        for body in [
            r#"{"auth_mode": "apikey", "tokens": {"access_token": "tok", "account_id": "acct"}}"#,
            r#"{"auth_mode": "chatgpt", "tokens": {"access_token": "", "account_id": "acct"}}"#,
            r#"{"auth_mode": "chatgpt", "tokens": {"access_token": "   ", "account_id": "acct"}}"#,
            r#"{"auth_mode": "chatgpt", "tokens": {"account_id": "acct"}}"#,
            "{}",
            "not json",
        ] {
            std::fs::write(&path, body).unwrap_or_else(|e| panic!("rewrite: {e}"));
            assert!(
                codex_session(&path, 1_048_576)
                    .unwrap_or_else(|e| panic!("session read failed: {e}"))
                    .is_none(),
                "found a session in {body}"
            );
        }

        // Access token without account_id is a typed invalid error (no JWT fallback).
        for body in [
            r#"{"auth_mode": "chatgpt", "tokens": {"access_token": "codex-access-only-fake", "id_token": "codex-id-ignored-fake"}}"#,
            r#"{"auth_mode": "chatgpt", "tokens": {"access_token": "codex-access-only-fake", "account_id": "   "}}"#,
        ] {
            std::fs::write(&path, body).unwrap_or_else(|e| panic!("rewrite: {e}"));
            let error = codex_session(&path, 1_048_576)
                .expect_err("access token without account_id must fail");
            assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");
            for rendered in [format!("{error}"), format!("{error:?}")] {
                assert!(
                    !rendered.contains("codex-access-only-fake"),
                    "leaked token in {rendered}"
                );
            }
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn codex_session_read_leaves_the_file_untouched() {
        let dir = temp_dir("codex-readonly");
        let path = dir.join("auth.json");
        let original = fixture("codex-auth.json");
        std::fs::write(&path, &original).unwrap_or_else(|e| panic!("write fixture: {e}"));
        let before: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("list dir: {e}"))
            .map(|entry| entry.expect("dir entry").file_name())
            .collect();
        drop(codex_session(&path, 1_048_576));
        let after = std::fs::read(&path).unwrap_or_else(|e| panic!("re-read: {e}"));
        assert_eq!(after, original.as_bytes(), "session read mutated the file");
        let later: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("list dir: {e}"))
            .map(|entry| entry.expect("dir entry").file_name())
            .collect();
        assert_eq!(before, later, "session read created or removed files");
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn codex_session_caps_runaway_files_and_handles_missing_file() {
        let dir = temp_dir("codex-cap");
        let path = dir.join("auth.json");
        std::fs::write(&path, "x".repeat(300)).unwrap_or_else(|e| panic!("write: {e}"));
        let error = codex_session(&path, 64).expect_err("oversized file must fail");
        assert!(
            matches!(error, PollError::Oversized { limit: 64 }),
            "got {error:?}"
        );
        assert!(
            codex_session(&dir.join("missing.json"), 64)
                .unwrap_or_else(|e| panic!("missing file errored: {e}"))
                .is_none()
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn codex_session_refuses_fifo_and_symlink_before_open() {
        let dir = temp_dir("codex-non-regular");
        let fifo = dir.join("fifo-auth.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap_or_else(|e| panic!("spawn mkfifo: {e}"));
        assert!(status.success(), "mkfifo(1) must exist to run this test");
        let error = codex_session(&fifo, 64).expect_err("a FIFO must be refused");
        assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");

        let real = dir.join("real.json");
        std::fs::write(&real, fixture("codex-auth.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));
        let linked = dir.join("auth.json");
        std::os::unix::fs::symlink(&real, &linked).unwrap_or_else(|e| panic!("symlink: {e}"));
        let error = codex_session(&linked, 1_048_576).expect_err("a symlink must be refused");
        assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");
        drop(std::fs::remove_dir_all(&dir));
    }

    fn assert_sentinel_only_in_header(
        request: &str,
        sentinel: &str,
        expected_header: &str,
        expected_value: &str,
    ) {
        let mut saw = false;
        for line in request.lines().filter(|line| line.contains(sentinel)) {
            let Some((name, value)) = line.split_once(':') else {
                panic!("{sentinel} appeared outside a header line: {line}");
            };
            assert_eq!(
                name.to_ascii_lowercase(),
                expected_header,
                "{sentinel} appeared outside {expected_header} header: {line}"
            );
            assert_eq!(value.trim(), expected_value);
            saw = true;
        }
        assert!(saw, "{expected_header} header missing: {request}");
    }

    #[test]
    fn codex_plan_poll_sends_bearer_and_account_header_and_surfaces_401() {
        let dir = temp_dir("codex-poll");
        let path = dir.join("auth.json");
        std::fs::write(&path, fixture("codex-auth.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));
        let session = codex_session(&path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");

        let served = serve_once(ok_json(&fixture("codex-usage.json")));
        let endpoint = served.endpoint.replace(
            "/api/v1/users/me/plan/usage-limits",
            "/backend-api/wham/usage",
        );
        let snapshot = poll_codex_plan(&endpoint, &session, &limits())
            .unwrap_or_else(|e| panic!("poll failed: {e}"));
        assert_eq!(snapshot.provider, "codex");
        assert!(close(used_percent_of(&snapshot.primary), 42.5));
        assert!(close(used_percent_of(&snapshot.secondary), 17.25));

        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no request");
        assert!(request.starts_with("GET /backend-api/wham/usage "));
        let access_sentinel = "codex-access-token-sentinel-fake";
        let account_sentinel = "codex-account-id-sentinel-fake";
        assert_sentinel_only_in_header(
            &request,
            access_sentinel,
            "authorization",
            &format!("Bearer {access_sentinel}"),
        );
        assert_sentinel_only_in_header(
            &request,
            account_sentinel,
            "chatgpt-account-id",
            account_sentinel,
        );
        assert!(!request.contains("codex-refresh-token-sentinel-fake"));
        assert!(!request.contains("codex-id-token-sentinel-fake"));

        let served = serve_once(http_response("401 Unauthorized", &[], "{}"));
        let error =
            poll_codex_plan(&served.endpoint, &session, &limits()).expect_err("401 must fail");
        assert!(
            matches!(error, PollError::Auth { status: 401 }),
            "got {error:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn gemini_session_reads_token_read_only_and_guards_non_regular_files() {
        let dir = temp_dir("gemini-session");
        assert_eq!(
            gemini_creds_path(Some("/opt/gemini-home"), &dir),
            PathBuf::from("/opt/gemini-home/.gemini/oauth_creds.json")
        );
        assert_eq!(
            gemini_creds_path(Some("  /opt/gemini-home  "), &dir),
            PathBuf::from("/opt/gemini-home/.gemini/oauth_creds.json")
        );
        assert_eq!(
            gemini_creds_path(Some("   "), &dir),
            dir.join(".gemini").join("oauth_creds.json")
        );
        let expected_path = gemini_creds_path(None, &dir);
        assert_eq!(expected_path, dir.join(".gemini").join("oauth_creds.json"));
        std::fs::create_dir_all(expected_path.parent().expect("parent"))
            .unwrap_or_else(|e| panic!("mkdir: {e}"));
        let original = fixture("gemini-oauth-creds.json");
        std::fs::write(&expected_path, &original).unwrap_or_else(|e| panic!("write fixture: {e}"));

        let session = gemini_session(&expected_path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");
        let debug = format!("{session:?}");
        for sentinel in [
            "gemini-access-token-sentinel-fake",
            "gemini-refresh-token-sentinel-fake",
        ] {
            assert!(!debug.contains(sentinel), "leaked {sentinel} in {debug}");
        }
        assert_eq!(
            std::fs::read(&expected_path).unwrap_or_else(|e| panic!("re-read: {e}")),
            original.as_bytes(),
            "session read mutated the file"
        );

        let scratch = dir.join("scratch.json");
        for body in [
            "{}",
            r#"{"refresh_token": "only-refresh"}"#,
            r#"{"access_token": "   "}"#,
            "not json",
            "[]",
        ] {
            std::fs::write(&scratch, body).unwrap_or_else(|e| panic!("rewrite: {e}"));
            assert!(
                gemini_session(&scratch, 1_048_576)
                    .unwrap_or_else(|e| panic!("session read failed: {e}"))
                    .is_none(),
                "found a session in {body}"
            );
        }

        std::fs::write(&scratch, "x".repeat(300)).unwrap_or_else(|e| panic!("write: {e}"));
        let error = gemini_session(&scratch, 64).expect_err("oversized file must fail");
        assert!(
            matches!(error, PollError::Oversized { limit: 64 }),
            "got {error:?}"
        );
        assert!(
            gemini_session(&dir.join("missing.json"), 64)
                .unwrap_or_else(|e| panic!("missing file errored: {e}"))
                .is_none()
        );

        #[cfg(unix)]
        {
            let fifo = dir.join("fifo-creds.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap_or_else(|e| panic!("spawn mkfifo: {e}"));
            assert!(status.success(), "mkfifo(1) must exist to run this test");
            let error = gemini_session(&fifo, 64).expect_err("a FIFO must be refused");
            assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");

            let linked = dir.join("linked-creds.json");
            std::os::unix::fs::symlink(&expected_path, &linked)
                .unwrap_or_else(|e| panic!("symlink: {e}"));
            let error = gemini_session(&linked, 1_048_576).expect_err("a symlink must be refused");
            assert!(matches!(error, PollError::Invalid { .. }), "got {error:?}");
        }
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn gemini_plan_poll_posts_project_with_bearer_and_surfaces_401() {
        let dir = temp_dir("gemini-poll");
        let path = dir.join("oauth_creds.json");
        std::fs::write(&path, fixture("gemini-oauth-creds.json"))
            .unwrap_or_else(|e| panic!("write fixture: {e}"));
        let session = gemini_session(&path, 1_048_576)
            .unwrap_or_else(|e| panic!("session read failed: {e}"))
            .expect("session missing");

        let served = serve_once(ok_json(&fixture("gemini-quota.json")));
        let endpoint = served.endpoint.replace(
            "/api/v1/users/me/plan/usage-limits",
            "/v1internal:retrieveUserQuota",
        );
        let snapshot = poll_gemini_plan(&endpoint, &session, None, &limits())
            .unwrap_or_else(|e| panic!("poll failed: {e}"));
        assert_eq!(snapshot.provider, "gemini");
        assert!(close(used_percent_of(&snapshot.primary), 35.0));
        assert_eq!(snapshot.extras.len(), 2);

        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no request");
        assert!(request.starts_with("POST /v1internal:retrieveUserQuota "));
        let access_sentinel = "gemini-access-token-sentinel-fake";
        assert_sentinel_only_in_header(
            &request,
            access_sentinel,
            "authorization",
            &format!("Bearer {access_sentinel}"),
        );
        assert!(
            request.contains(r#"{"project":"gemini-project-fixture"}"#),
            "project body missing: {request}"
        );
        assert!(!request.contains("gemini-refresh-token-sentinel-fake"));

        // Explicit project override wins over the session's stored project.
        let served = serve_once(ok_json(&fixture("gemini-quota.json")));
        let endpoint = served.endpoint.replace(
            "/api/v1/users/me/plan/usage-limits",
            "/v1internal:retrieveUserQuota",
        );
        poll_gemini_plan(&endpoint, &session, Some("override-project"), &limits())
            .unwrap_or_else(|e| panic!("poll with override failed: {e}"));
        let request = served
            .request
            .recv_timeout(Duration::from_secs(5))
            .expect("server saw no override request");
        assert!(
            request.contains(r#"{"project":"override-project"}"#),
            "override project missing: {request}"
        );

        let served = serve_once(http_response("401 Unauthorized", &[], "{}"));
        let error = poll_gemini_plan(&served.endpoint, &session, None, &limits())
            .expect_err("401 must fail");
        assert!(
            matches!(error, PollError::Auth { status: 401 }),
            "got {error:?}"
        );
        drop(std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn poller_source_carries_no_background_machinery() {
        let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/poller.rs"))
            .unwrap_or_else(|e| panic!("read poller source: {e}"));
        let banned = [
            "loop",
            "while",
            "spawn",
            "thread",
            "async",
            "await",
            "sleep",
            "tokio",
            "watcher",
            "daemon",
            "interval",
            "schedule",
            "background",
        ];
        for token in source.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            assert!(
                !banned.contains(&token),
                "poll path must stay one-shot; found `{token}`"
            );
        }
    }

    #[test]
    fn poll_functions_are_one_shot_by_signature() {
        // A watcher or recurring handle could not satisfy these fn-pointer
        // types: each poll returns an owned snapshot for one explicit call.
        let _: fn(&str, &PollSecret, &PollLimits) -> Result<ProviderUsageSnapshot, PollError> =
            poll_clinepass;
        let _: fn(
            &str,
            &CodexPlanSession,
            &PollLimits,
        ) -> Result<ProviderUsageSnapshot, PollError> = poll_codex_plan;
        let _: fn(
            &str,
            &GeminiPlanSession,
            Option<&str>,
            &PollLimits,
        ) -> Result<ProviderUsageSnapshot, PollError> = poll_gemini_plan;
        let _: fn(&str, &PollSecret, &PollLimits) -> Result<ProviderUsageSnapshot, PollError> =
            poll_warp;
    }
}
