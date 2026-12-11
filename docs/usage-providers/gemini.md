# Gemini plan usage (usage source)

Poller and fixtures verified 2026-12-02 against this repo's code
(`crates/superai-usage/src/poller.rs`, `gemini_session`, `parse_gemini_quota`,
`poll_gemini_plan`) and fixtures
(`crates/superai-usage/tests/fixtures/usage-providers/gemini-oauth-creds.json`,
`gemini-quota.json`). The endpoint and payload shapes come from magpie's Google
Code Assist reader; no live account was polled.

## Where usage truth lives

One POST to `https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota`
with `Authorization: Bearer <access_token>`, `Content-Type: application/json`,
and body `{"project":"<id>"}` when a Google Cloud project id is supplied or
present in the credentials file, or `{}` otherwise.

### Shape the poller parses

The response object holds a `buckets` array of per-model entries with
`modelId`, `remainingFraction`, and optional `resetTime` (RFC 3339). Entries
ending in `_vertex` are skipped, duplicate `modelId` values keep the first
measured entry, and entries with a missing or null `remainingFraction` are
skipped. Each kept entry becomes a `NamedLane` in `extras` sorted by `modelId`
with `used_percent = (1.0 - remainingFraction) * 100.0`, and the highest-used
bucket fills `primary`. `secondary` and `tertiary` stay unavailable.

## Auth material

`gemini_session` reads `$GEMINI_CLI_HOME/.gemini/oauth_creds.json` when
`GEMINI_CLI_HOME` is set and non-blank, else `~/.gemini/oauth_creds.json`
(resolved by `gemini_creds_path`), read-only, taking `access_token` (wrapped in
`PollSecret`) plus an optional `project`. Refresh tokens are ignored and never
leave the file. `expiry_date` is not checked locally, so an expired stored
token is sent as-is and surfaces as `PollError::Auth { status: 401 }`. Missing,
unparsable, or token-less files return `None`; symlinks, FIFOs, swapped inodes,
and oversized files are refused.

## Window strategy and reset semantics

Window strategy `endpoint`. Each model bucket reports its own `resetTime` when
present; `window_minutes` is not reported by this endpoint.

## Pricing

Subscription quota only; this poller reports utilization fractions, not USD
spend.

## Upstream links

- Poller and sign-in reader: `crates/superai-usage/src/poller.rs`
  (`gemini_creds_path`, `gemini_session`, `parse_gemini_quota`,
  `poll_gemini_plan`).
- Fixtures:
  `crates/superai-usage/tests/fixtures/usage-providers/gemini-oauth-creds.json`,
  `crates/superai-usage/tests/fixtures/usage-providers/gemini-quota.json`.
- Registry row: `crates/superai-usage/assets/usage-providers.json` (`gemini`).
