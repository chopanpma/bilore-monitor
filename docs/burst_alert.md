# burst_alert

Source: `src/burst_alert.rs` (pure) · `main.rs` (`BurstState`, the MON-030 block after the value-area alert) ·
New 2026-12-01 (MON-030, user request).

A Telegram message for **manual trading** when the user's best setup shows up: a 5-minute move of 5+ pt
with price back 1+ pt from that move's extreme. It names the fade and how many of five pre-trade lights are
green. It never trades. The metrics are the cockpit's pre-trade panel's, from the same code
(`bilore_core::tape`, CORE-017).

```mermaid
flowchart TD
    T["every tick (replay included): tick-rule side, keep the last 61 min"] --> L{"live tick, new second?"}
    L -- yes --> M["tape::metrics(last hour, now)"]
    M --> E{"abs(5-min move) >= 5 and >= 1 pt off its extreme?"}
    E -- no --> X["nothing"]
    E -- yes --> F["fade = Short after a move up / Long after a move down"]
    F --> G["lights: Active · Noise < 2 · not fading a 15+ pt hour · no absorption against · no release window (vol gate)"]
    G --> R{"10 minutes since the last alert?"}
    R -- yes --> S["Telegram: burst, fade, distance from the extreme, N of 5 green, each light, the user's record"]
```

Example:

```
🔔 MESZ6 Burst ↑ +6.50 pt in 5 min — fade = SHORT, 1.50 pt off the high 7758.00 (last 7756.50)
3 of 5 green:
✅ Active: 30-min range 14.00 pt
⚠️ Noise 3.25 pt/min — 1 lot, 4-pt stop, 4-pt target
⚠️ Last hour +20.00 pt — the short fades a 15+ pt hour (your record 56%)
✅ No absorption against the short (imbalance +0.00)
✅ No release window
Your fades of a 5+ pt burst 1+ pt off: 68% won, +$3,836 (n=65, Apr–Nov). Taken mechanically the same entries lost — look at the chart before you click.
```

**Why this trigger** (the user's 612 trades Apr–Nov 27, the 11-24 outlier out, checked before building):

| | Won | Net | n |
|---|---|---|---|
| Fading a 5+ pt burst 1+ pt off, Apr–Sep 14 | 67% | +$1,935 | 36 |
| The same, Sep 15–Nov 27 | 69% | +$1,901 | 29 |
| Bursts 5+ at Noise 5+ (why Noise is a light, not a condition) | 71% | +$3,339 | 42 |
| No burst | 51% | −$2,513 | 387 |

Strictly all green (Noise < 2 with a burst) happened once in 54 days. Taken mechanically, the same entries
lost in every period (`bilore-ml-rs/docs/findings/2026-11-27-rule-search.md`). Different from the
value-area alert (MON-011): only 10 of 122 burst moments in 2026-10-08..11-27 came within 5 minutes of one.
On recorded ticks it would have fired about 22 times a trading day.

| Symbol | Purpose | Tests |
|---|---|---|
| `evaluate()` | Trigger, fade direction, the five lights | `a_five_point_burst_pulled_back_a_point_alerts_the_fade`, `the_burst_alert_counts_its_green_lights` |
| `Throttle::allow()` | At most one alert per 10 minutes | `the_burst_alert_rests_ten_minutes` |
| `message()` | The Telegram text | `the_burst_alert_message_names_the_fade_and_the_lights` |
