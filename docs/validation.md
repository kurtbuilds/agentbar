# Validation against tokscale

AgentBar's parsers and cost formula are ported from
[tokscale](https://github.com/junhoyeo/tokscale) (MIT). This page records a
cross-check of daily totals per source against tokscale on one developer
machine's real logs. Only aggregates are recorded here.

## Method

- Date: 2026-12-11. tokscale 4.25.0 from the local npx cache
  (`npx --no-install tokscale@latest graph --offline -c <client>`), which
  prints per-day token buckets, message counts and cost per model.
- AgentBar: a fresh temporary database,
  `agentbar --db <tmp> ingest`, then
  `agentbar --db <tmp> --no-ingest --rollover-hour 0 daily --source <s> --json`.
  `--rollover-hour 0` makes days calendar days in local time, like tokscale;
  it overrides the rollover hour stored in the database for that run.
- Compared every day both tools report through 2026-12-10 (today is
  excluded because sessions were still being written). For each source:
  days present in only one tool, days whose token total differs by more than
  1%, and aggregates per token bucket, event count and cost.
- Both tools price with their bundled models.dev snapshots; cost compares
  only models both can price.

Target: within 1% per source.

## Results

| Source      | Days | Days only in one tool | Days > 1% tokens | Tokens Δ  | Events (ours / tokscale) | Cost Δ   |
|-------------|-----:|----------------------:|-----------------:|----------:|-------------------------:|---------:|
| Claude Code |   31 |                     0 |                0 | −0.0041%  | 13,039 / 13,040          | −0.043%  |
| Codex       |   76 |                     0 |               2* | 0.0000%   | 10,350 / 10,350          | −0.032%  |
| Antigravity |    4 |                     0 |                0 | 0.0000%   | 108 / 108                | 0.000%   |

Aggregate volumes compared: about 1.75B Claude Code tokens ($1,019),
1.11B Codex tokens ($1,271) and 12M Antigravity tokens ($4.62).

Per bucket, Claude Code differs by at most 0.11% (cache writes); Codex and
Antigravity match exactly in every bucket (input, output, reasoning, cache
read).

\* Codex totals are identical, but on two pairs of adjacent days a single
call lands on the other side of midnight: when a rollout repeats a
`token_count` snapshot after an idle gap, the two tools pick different
timestamps for that call. The day totals swap; nothing is lost or counted
twice.

Claude Code's residual differences are a handful of calls attributed to a
different session or day for logs written while the comparison ran, and
one call on the last day; all well under the target.

## Fixes made

- **Codex priority service tier.** A rollout's
  `event_msg`/`thread_settings_applied` line with
  `service_tier: "priority"` bills later calls at twice the standard rate
  (until a later settings line names another tier; long-context pricing
  still applies underneath). AgentBar ignored it and reported Codex cost
  27% below tokscale ($926.55 vs $1,271.48). The Codex parser now tags
  such calls with a ` (priority)` model suffix and pricing doubles them.
  Codex parser version 3 and pricing algorithm version 3 force existing
  databases to reparse and reprice. After the fix: −0.032%.

## Known gaps

- Models missing from the bundled snapshot are unpriced (counted as tokens,
  no cost) rather than guessed. At the time of the check that was
  `gpt-6.3-astra`, first used that day; tokscale
  prices it from a newer catalog. It falls outside the comparison window
  above.
