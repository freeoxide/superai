# Codex CLI rollouts (usage source)

Reader verified 2026-10-13 against this repo's reader
(`crates/superai-usage/src/reader/jsonl.rs`, `scan_codex_rollouts`) and its
fixtures (`crates/superai-usage/tests/fixtures/codex/`); plan-usage poller
added 2026-12-02 against magpie's shape (not live-polled). The porting origin
is CodexBar's `CostUsageScanner` (record cap at `CostUsageScanner.swift:4923`);
this repo's code is the authority. Harness background:
[../harness-configs/codex-cli.md](../harness-configs/codex-cli.md),
[../harness-configs/oh-my-codex.md](../harness-configs/oh-my-codex.md).

## Where usage truth lives

Rollout JSONL under the session roots (`codex_sessions_roots` in
`crates/superai-usage/src/reader/jsonl.rs:85`): `CODEX_HOME/sessions` and the
sibling `CODEX_HOME/archived_sessions`, defaulting to `~/.codex` when
`CODEX_HOME` is unset or blank. Every `*.jsonl` file under those roots is
scanned; hidden entries, symlinks, and non-regular files are skipped. The
family is `codex = [codex-cli, oh-my-codex]` because oh-my-codex inherits
`CODEX_HOME`, so the store is scanned once for both harness ids.

### Shape the reader parses

Four line kinds matter:

- `session_meta`: sets the file-scoped session id from `payload.id` (first
  valid id up to 1024 bytes wins; files without one leave the session id
  unset).
- `turn_context`: sets the file-scoped model from `payload.model`,
  `payload.model_name`, `payload.info.model`, or `payload.info.model_name`,
  in that order.
- `event_msg` with `payload.type == "token_count"`: the usage record. Needs
  top-level `timestamp` (RFC 3339) and `payload.info` with token counters.
  Model resolution tries `info.model`, `info.model_name`, the payload, the
  line, then the file-scoped `turn_context` model.
- `token_usage_record`: the ledger record. Needs top-level `timestamp`
  (RFC 3339) and a `payload.thread_token_usage` object. Model resolution
  tries the payload, the line, then the file-scoped `turn_context` model.

Token counters sit in one of three places: `info.total_token_usage`
(cumulative) or, when absent, `info.last_token_usage` (per-request, emitted
whole) on `token_count` events, and `payload.thread_token_usage`
(cumulative) on `token_usage_record` lines. The counters are `input_tokens`,
`output_tokens`, and cached reads under either spelling
`cached_input_tokens` or `cache_read_input_tokens` (the larger valid value
wins; any present-but-unreadable spelling spoils the payload). All three
feed one per-file watermark: cumulative shapes emit their delta against the
high-water mark and a per-request emission is absorbed into it, so event and
ledger records of the same thread count it once and a regressing total is
treated as a stale replay that re-emits nothing. Codex records cached reads
as a subset of `input_tokens`; the event splits them, so the input rate
covers only the uncached remainder and cache reads price at the cache-read
rate. Events are tagged provider `openai`. Records cap at 256 KiB.

Fixture example: `tests/fixtures/codex/sessions/2026/10/13/rollout-main.jsonl`.

## Auth material

Rollout scanning needs no credentials because rollout files carry token counts
and model ids only.

Plan-usage polling (`poll_codex_plan` in `crates/superai-usage/src/poller.rs`)
reads the existing ChatGPT sign-in from `CODEX_HOME/auth.json` (default
`~/.codex/auth.json`, resolved by `codex_auth_path`) through `codex_session`.
The read is read-only and never refreshes or writes the file. It takes
`tokens.access_token` and `tokens.account_id` into `CodexPlanSession` (both
wrapped in `PollSecret`), returns `None` when `auth_mode` is `apikey` or no
access token is present, and refuses symlinks, FIFOs, and access tokens without
an `account_id`.

`poll_codex_plan` sends one GET to `https://chatgpt.com/backend-api/wham/usage`
with `Authorization: Bearer` and `chatgpt-account-id`, then parses
`rate_limit.primary_window` and `rate_limit.secondary_window` with
`parse_codex_usage` (an absent or null `rate_limit` yields an all-unavailable
snapshot, matching magpie). The response shape in
`tests/fixtures/usage-providers/codex-usage.json` is assumed from magpie's
parser; no live account was polled. The second endpoint in the registry row
(`.../rate-limit-reset-credits`) remains registry data only.

## Window strategy and reset semantics

Same as the other local readers: `provider-only` fill, because rollouts carry
no quota denominator. `resets_at` is computed only for the month window (first
instant of the next month, system zone); session and week report null.
DST-deleted next-month midnights fail the month window with an error.

## Pricing

`RateTable` estimates, USD per 1M tokens: bundled first-party list prices
(fetched 2026-10-13 from anomalyco/models.dev, provider `openai`) merged with
any loadable models.dev cache under
`$XDG_CACHE_HOME/superai/model-pricing/models-dev.json`. The openai rows price
input, output, and cache-read; no cache-write rate exists, matching the
artifact shape. Estimates, never a bill; skipped lines and unreadable
artifacts make totals floors.

## Upstream links

- Reader and caps: `crates/superai-usage/src/reader/jsonl.rs`,
  `crates/superai-usage/src/reader.rs` (256 KiB record cap).
- Poller and sign-in reader: `crates/superai-usage/src/poller.rs`
  (`codex_session`, `parse_codex_usage`, `poll_codex_plan`).
- Fixtures: `crates/superai-usage/tests/fixtures/codex/`,
  `crates/superai-usage/tests/fixtures/usage-providers/codex-auth.json`,
  `crates/superai-usage/tests/fixtures/usage-providers/codex-usage.json`.
- Registry row: `crates/superai-usage/assets/usage-providers.json` (`codex`).
- Harness config surface: [../harness-configs/codex-cli.md](../harness-configs/codex-cli.md).
