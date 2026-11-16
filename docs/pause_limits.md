# pause_limits

Source: `src/pause_limits.rs` (pure) · `main.rs` `pause_statuses` + `db::fetch_pause_record` · appended
to the daily summary by `send_daily_summary` · New 2026-11-16 (MON-029).

Each strategy with a `[pause_limits.<slug>]` table in `bilore-ml/config/trading_rules.toml` is judged
against its **own backtest's worst case**, not against a bad week. Reaching a limit advises a pause
(`bilore disable <slug>`) and a re-validation of the backtest; the monitor never disables by itself.

```mermaid
flowchart LR
    T["trading_rules.toml<br/>[pause_limits.slug]"] --> R[read_limits]
    D["shadow_trades_v2<br/>won / lost / expired, in order"] --> S[status]
    R --> S
    S -->|drawdown = total − peak<br/>losing weeks = trailing negative Mon-weeks| X[section]
    X --> M["Daily summary:<br/>ok · or ⚠️ PAUSE: bilore disable slug"]
```

| Strategy | Limits | Backtest worst case (year, 53 weeks) |
|---|---|---|
| fade-roll-overnight | −$1,200 drawdown · 6 losing weeks in a row | −$1,162.50 · 5 in a row · 23 of 53 weeks lost · +$42/week mean |

The record is shadow, not live: a target that price only touched counts as a win in shadow (#63,
2026-11-11), so it is slightly optimistic.

| Symbol | Purpose | Tests |
|---|---|---|
| `read_limits()` | the tables; missing or non-positive values are errors | `pause_limits_are_read_per_strategy` |
| `status()` | drawdown from the peak, trailing losing weeks, broken | `drawdown_and_losing_weeks_are_measured_from_the_record` |
| `section()` | the summary lines | `the_summary_section_advises_a_pause` |
