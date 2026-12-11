# Plan

Status: 2026-12-11. The magpie gap map work is merged. The 23 bundles in superai PR #14 are on master, as are the bun and pnpm backends in toride PR #26 and the llmproxy side (PR #9). Four bundles were left out at planning. Publishing toride 0.2.0 is still open.

The gap map came out of reading magpie (github.com/yetone/magpie) against superai, toride and llmproxy. Its bundle ids are used in the description of PR #14 and here. This file keeps what is still open from that work and adds what lies outside it. Residuals older than the gap map are in `docs/plans/master-plan.md`.

## Publish first

- Publish the toride 0.2.0 crates to crates.io. The workspace is versioned 0.2.0, and crates.io has 0.1.0 only, for every crate superai depends on: toride-apps, toride-registry, toride-runner, toride-proxy and toride-wireguard. superai is on `0.1`, so it cannot see a bun or pnpm backend until the publish. This blocks S23.

## Bundles that are partly built

### S7: OpenCode model list from the provider's models

Built: name, token limits and modalities for each model, synced into the OpenCode and Mimo Code entries.

Not built: reasoning effort variants and cost. A provider definition has one reasoning flag and no cost field, so there is nothing to write.

Waits on a decision: where variants and cost would come from.

### S23: vendor self-updaters, bun and pnpm

Built: an update by the vendor's own updater, run through the command seam, with no receipt written.

Not built in superai: bun and pnpm as install methods. The backends for both are merged in toride PR #26.

To do in superai:

- `Bun` and `Pnpm` in `InstallMethodKind`, mapped to `InstallMethod::Bun` and `InstallMethod::Pnpm` through the toride bridge, with install, update and uninstall arms.
- A bun or pnpm listing must count as provenance, as the other managers' listings do, so that an update or an uninstall can be planned from it.
- Rows in `crates/superai-core/assets/install_catalog.json` that name either tool, only where the package id was checked against the live registry.

Waits on the toride publish, and should not merge before it.

### S25: plan usage for Claude, Codex and Gemini

Built: the Codex and Gemini pollers.

Not built: Claude's. The registry names Claude's endpoint (`https://api.anthropic.com/api/oauth/usage?cedar_ember=1`) and its token file (`~/.claude/.credentials.json`), and nothing polls either. magpie does not call that endpoint either. It runs `claude -p /usage --output-format json --verbose` and keeps the `rate_limits` part of what Claude Code prints.

Waits on a decision: which of the two routes superai takes. Reading the token file means the clinepass discipline: open it read-only, call only the endpoint the registry names, over https, once, within bounds, and print nothing of the token. The other route runs the user's `claude` binary and parses its report.

### S26: prices by time, context length and aliases

Built: the context-length tiers and the alias matching.

Not built: prices by time of day. No rate source has them. The bundled rates carry no peak window, and on 2026-12-04 models.dev had 1,081 tiers, all of them context tiers.

Waits on a rate source that carries a peak window.

S6 is built now, static headers and the model catalog file together. Nineteen bundles are built (S1 to S4, S6, S8, S10, S12 to S21, S24 and S27), and 4 were left out.

## Left out at planning

Each can be reopened by what it lacks.

- S5, Gemini CLI provider surface. The harness catalog marks Gemini CLI retired, and the install catalog has no entry for it.
- S9, Goose provider strategy. The research is recorded now. `docs/harness-configs/goose.md` has both layouts magpie writes, a file under `custom_providers/` and `active_provider` with a `providers` entry, and the fields each carries. Building the strategy waits on four decisions: which layout superai writes, the declarative file, the config entry or both; where the credential lives, in the environment superai manages or in Goose's secret storage; whether models are listed in the file or fetched from the provider; and which protocols get an engine value, with the rest refused. Nothing else is missing for it.
- S22, direct downloads of verified artifacts. The design is in toride-installer (`installer.rs`, `extract.rs`) and is to be ported, not depended on, because toride-installer is async-only. No install catalog entry names a release artifact it could fetch.
- S28, quota history and a finer ledger cross-check. No shipped command would read a history file.

## Smaller items left by reviews

Each is a small change or a judgement call. All four are in toride.

- toride. `resolve_npm` checks the package and the version on install, and copies the package straight into `npm remove -g` on uninstall. The bun and pnpm arms refuse a name that is not `name` or `@scope/name` on both.
- toride. `ssh_data::tests::tmp_candidate_stamp_ignores_unrelated_churn_and_tracks_new_candidates` fails on the machine this was written on, on master as well: the memo of the temp candidates is reused unless the directory's mtime moved, and the test's writes land in one tick.
- toride. The runner cuts stderr at 4 KiB. A credential URL across the cut keeps its password prefix. Redact before the cut.
- toride. bun below 1.3 and pnpm below 10 were not tried.

## The interface layer

There is no GPUI code. `superai-cli` is a placeholder with the `usage` and `vps` commands. `docs/goal.md` puts the interface after core, GPUI first. The decision is when core is done enough to start, and which screen comes first.

## Checking

- GitHub often cancels a macOS job for lack of a hosted runner. A cancelled job is not a pass. Re-run it.
- No test sends a request to a real vendor or opens a real credential file. Keep it that way.
