# Plan

Status: written 2026-12-11. Everything in this file is open. The rest of the magpie gap map is built: 23 of its 27 bundles are on `feat/magpie-gap` (superai PR #14), the bun and pnpm backends one of them needs are on `feat/apps-bun-pnpm` (toride PR #26), and the llmproxy side is on llmproxy master (PR #9). Four bundles were left out at planning.

The gap map came out of reading magpie (github.com/yetone/magpie) against superai, toride and llmproxy. Its bundle ids are used in the description of PR #14 and here. That description also lists every limit its reviews left open. This file keeps the ones that are work of their own and adds what lies outside that pull request. Residuals older than the gap map are in `docs/plans/master-plan.md`.

## Merge and publish first

Work on master waits on these three.

- Merge superai PR #14. It holds the 23 bundles.
- Merge toride PR #26. It holds the bun and pnpm backends and the two `InstallMethod` kinds.
- Publish the toride 0.2.0 crates to crates.io. The workspace is versioned 0.2.0, and crates.io has 0.1.0 only, for every crate superai depends on: toride-apps, toride-registry, toride-runner, toride-proxy and toride-wireguard. superai is on `0.1`, so it cannot see a bun or pnpm backend until the publish.

## Bundles that are partly built

### S6: Codex provider headers and a model catalog file

Built: a provider's static headers as `http_headers`.

Not built: the file behind Codex's `model_catalog_json`, which puts a gateway's models into Codex's model picker. The shape of that file is recorded nowhere in this repository.

To do: read the shape from Codex's source and write it into `docs/harness-configs/codex-cli.md`. Then render the provider's model list into that file through the transactional create, and point `~/.codex/config.toml` at it through the normal write. No token goes into the config.

Can start now.

### S7: OpenCode model list from the provider's models

Built: name, token limits and modalities for each model, synced into the OpenCode and Mimo Code entries.

Not built: reasoning effort variants and cost. A provider definition has one reasoning flag and no cost field, so there is nothing to write.

Waits on a decision: where variants and cost would come from.

### S23: vendor self-updaters, bun and pnpm

Built: an update by the vendor's own updater, run through the command seam, with no receipt written.

Not built in superai: bun and pnpm as install methods. The backends for both are in toride PR #26.

To do in superai:

- `Bun` and `Pnpm` in `InstallMethodKind`, mapped to `InstallMethod::Bun` and `InstallMethod::Pnpm` through the toride bridge, with install, update and uninstall arms.
- A bun or pnpm listing must count as provenance, as the other managers' listings do, so that an update or an uninstall can be planned from it.
- Rows in `crates/superai-core/assets/install_catalog.json` that name either tool, only where the package id was checked against the live registry.

Waits on the toride publish. It can be written before that against the toride branch with a `[patch]` entry, but it should not merge before the publish.

### S25: plan usage for Claude, Codex and Gemini

Built: the Codex and Gemini pollers.

Not built: Claude's. The registry names Claude's endpoint (`https://api.anthropic.com/api/oauth/usage?cedar_ember=1`) and its token file (`~/.claude/.credentials.json`), and nothing polls either. magpie does not call that endpoint either. It runs `claude -p /usage --output-format json --verbose` and keeps the `rate_limits` part of what Claude Code prints.

Waits on a decision: which of the two routes superai takes. Reading the token file means the clinepass discipline: open it read-only, call only the endpoint the registry names, over https, once, within bounds, and print nothing of the token. The other route runs the user's `claude` binary and parses its report.

### S26: prices by time, context length and aliases

Built: the context-length tiers and the alias matching.

Not built: prices by time of day. No rate source has them. The bundled rates carry no peak window, and on 2026-12-04 models.dev had 1,081 tiers, all of them context tiers.

Waits on a rate source that carries a peak window.

Of the other 22 bundles, 18 are built (S1 to S4, S8, S10, S12 to S21, S24 and S27), some with a smaller item below, and 4 were left out.

## Left out at planning

Each can be reopened by what it lacks.

- S5, Gemini CLI provider surface. The harness catalog marks Gemini CLI retired, and the install catalog has no entry for it.
- S9, Goose provider strategy. magpie writes one of two layouts, a file under `custom_providers/` or `active_provider` with a `providers` entry, and this repository's research records neither. It needs that research first.
- S22, direct downloads of verified artifacts. The design is in toride-installer (`installer.rs`, `extract.rs`) and is to be ported, not depended on, because toride-installer is async-only. No install catalog entry names a release artifact it could fetch.
- S28, quota history and a finer ledger cross-check. No shipped command would read a history file.

## Smaller items left by reviews

Each is a small change or a judgement call. All are in superai unless marked toride.

- Redaction. Any key holding `AUTH` has its value masked once it is 3 bytes or more, so `Author: Jane Doe` comes out redacted. After `=` only the first token is masked.
- Redaction. A child's output carried in an `OutputParse`, `Other` or `Io` error detail gets no shape mask.
- Claude Code. A removal with nothing recorded previews as supported and refuses at the commit. An endpoint on disk that is not a string survives a removal whose record names it.
- Update and uninstall. Receipts are read before the manager's own listing, so two receipts through different managers refuse even when the listing names the binary.
- Update and uninstall. The vendor route runs the updater before it compares versions.
- Update and uninstall. The executors trust the method a plan names and do not prove it again. The vendor route is the exception.
- Update and uninstall. `grok-build` has no update or uninstall test, and no test executes a cask uninstall on any system. Most of these tests run on unix only, on `#!/bin/sh` fakes.
- Permission audit. An activation whose launch fails after the swap returns the error alone, so the swap's exposure warnings reach nobody. A refusal through a relative link names the target as written, `..` included.
- Zed. `max_tokens` is the context window alone, and no capabilities object is written.
- OpenCode family. A template update, Mimo Code's skills surface and its detection still use the flat layout under the instance root. The add-or-update previews of OpenCode, Kilo CLI and Mimo Code warn about a missing auth sink although the render writes `options.apiKey`.
- OpenCode and Mimo Code. A synced model writes four modality words, `text`, `image`, `audio` and `video`. The provider data has no `pdf`, and a list the model declares replaces what the user wrote on that leaf.
- llmproxy import. A gateway that requires client keys cannot be imported.
- Windows. A path reported from a surface id keeps the `/` inside the id, as in `...\key\settings/providers.json`. It is the same file.
- toride. `resolve_npm` checks the package and the version on install, and copies the package straight into `npm remove -g` on uninstall. The bun and pnpm arms refuse a name that is not `name` or `@scope/name` on both.
- toride. `ssh_data::tests::tmp_candidate_stamp_ignores_unrelated_churn_and_tracks_new_candidates` fails on the machine this was written on, on master as well: the memo of the temp candidates is reused unless the directory's mtime moved, and the test's writes land in one tick.
- toride. The runner cuts stderr at 4 KiB. A credential URL across the cut keeps its password prefix. Redact before the cut.
- toride. bun below 1.3 and pnpm below 10 were not tried.

## The test suite and the temp directory

- Tests that probe the ambient PATH run whatever `opencode` and `npm` the machine has. One `opencode --version` leaves an `opencode` directory and a `.bun-<uid>-<hash>.so` file of about 9 MB in the temp directory, and `npm` leaves `node-compile-cache`. Nothing removes them.
- A fixture whose removal fails is printed on stderr, and no test fails on it.
- A CI step that runs the tests against an empty temp directory and fails on anything left would catch every leftover. The item above has to be fixed first, or named as allowed.

## The interface layer

There is no GPUI code. `superai-cli` is a placeholder with the `usage` and `vps` commands. `docs/goal.md` puts the interface after core, GPUI first. The decision is when core is done enough to start, and which screen comes first.

## Checking

- GitHub often cancels a macOS job for lack of a hosted runner. A cancelled job is not a pass. Re-run it.
- No test sends a request to a real vendor or opens a real credential file. Keep it that way.
