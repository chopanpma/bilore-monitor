//! Headless parallel monitor — runs v1's REAL logic (predict -> risk_params
//! -> trade_setup, faithfully ported to `bilore-ml-rs`) live, driven by a
//! Rust-trained model instead of v1's sklearn one, independent of
//! `daily_plans` (which `bilore_session.py` silently stopped writing to
//! since 2026-06-18). Tracks shadow trades in `shadow_trades_v2`, sends
//! `[V2]`-prefixed Telegram alerts on the same bot/chat as v1, for a
//! genuine LIVE comparison against v1's real historical track record (61.3%
//! win rate, `shadow_trades`) — after two backtests of this same logic came
//! back suspiciously strong (74-76% win rate) and couldn't be fully
//! verified clean, the decision was to trust forward-only live results
//! instead of chasing the backtest further.
//!
//! **Two strategies per symbol, independent (2026-09-18):** the original ML
//! pipeline (`ml-model`) plus the fade-toward-POC rule (`fade-poc`,
//! model-analysis.md §6.10's live lead — see `fade.rs`). Each has its own
//! open-trade slot (one open trade at a time, re-armed as soon as it
//! resolves — no per-day lock since 2026-09-29), so neither suppresses
//! the other's signals; every `shadow_trades_v2` row and Telegram alert
//! carries its strategy label (`bilore_core::strategy`,
//! contracts/strategies.md).
//!
//! Superseded 2026-09-08's structure-only version (`live_signal.rs`,
//! `bilore-backtest::signal`) — that logic is left in place (still used by
//! `bilore-backtest`'s fresh-signal generator) but no longer drives this
//! binary.
//!
//! **Multi-symbol (2026-09-16):** one process now serves every symbol in
//! `SYMBOLS` (comma-separated env, same convention as `bilore-tick-bridge`/
//! `bilore-cockpit`; `SYMBOL` is always included and always primary), each
//! with its own `PerSymbolState` — own model, own TPO profile, own
//! period-aggregator, own open shadow trade. A symbol that can't train yet
//! (not enough real-volume sessions — see `bilore_ml_rs::db`'s
//! `real_volume_cutoff`, e.g. MNQZ6/NQZ6 right after their tick backfill
//! starts) is skipped at startup rather than crashing the whole process,
//! and retried every ~60s until it has enough data — so a freshly-added
//! symbol comes online on its own once its backfill catches up, no restart
//! needed. `BRIDGE_FROM_SYMBOL` (set during a contract roll, e.g.
//! MESU6->MESZ6) applies ONLY to the primary `SYMBOL` — it must NOT leak
//! into other registered symbols' training, which have no relationship to
//! whatever contract the primary happens to be bridging from.

use anyhow::Result;
use bilore_core::market_structure::Direction;
use bilore_core::shadow_trader::{self, Outcome, ShadowTrade};
use bilore_core::strategy;
use bilore_ml_rs::model::{Config as ModelConfig, LogisticModel};
use bilore_ml_rs::predict::{predict, LivePeriodInput};
use bilore_ml_rs::risk::{risk_params, ModelQuality, Probabilities, RiskConfig, RiskParams};
use bilore_ml_rs::trade_setup::{trade_setup, ProfileLevels, SetupResult, TradeSetupConfig};
use bilore_ml_rs::{db as ml_db, features};
use bilore_ml_rs::live_state::{LiveModelState, LiveSetup};
use bilore_core::fade;
use bilore_monitor::period_agg::{PeriodAggregator, PeriodBar};
use bilore_backtest::gate;
use bilore_monitor::rolling::{self, RollConfig, RollingLevels};
use bilore_core::inventory::{self, ReferenceProfile};
use bilore_core::news;
use bilore_core::volatility::{Baseline, Release, CALENDAR_UNAVAILABLE};
use bilore_monitor::feed_watch::{FeedNotice, FeedWatch};
use bilore_monitor::va_alert;
use bilore_monitor::vol_gate::{Notice, VolGate};
use bilore_monitor::{burst_alert, daily_summary, db, exec, globex, half_back, levels, priorpoc, profile_fade, sound, telegram, wide};
use bilore_ml_rs::half_back::RefRange;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use chrono_tz::America::Chicago;
use ndarray::Array1;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::collections::HashMap;
use std::time::Duration;
use tpo_builder::profile::{rth_session_config, TpoProfile};

struct OpenTrade {
    db_id: i64,
    trade: ShadowTrade,
    /// Entry trust (0..1) captured at lock time — the same value persisted
    /// to `shadow_trades_v2.confidence`, echoed back in the result
    /// Telegram message (contracts/strategies.md, "Trust metric").
    trust: f64,
    /// When the trade was created (`signal_at`). Only ticks at/after this
    /// may move it — startup replays ~12h of ticks, and a restored trade
    /// must not get stopped out by prices from before it existed.
    since: DateTime<Utc>,
}

impl OpenTrade {
    fn sees(&self, tick_ts: DateTime<Utc>) -> bool {
        tick_ts >= self.since
    }
}

/// Whether a tick may generate a NEW setup: only live ticks, never the
/// startup replay (ticks before `live_from`). The replay only rebuilds
/// TPO/period/swing state — running signal logic over it re-created that
/// day's trades as duplicate rows on every restart (09-22's triple).
fn may_signal(tick_ts: DateTime<Utc>, live_from: DateTime<Utc>) -> bool {
    tick_ts >= live_from
}

/// A DB row back into an `OpenTrade` (restart restore). `None` for
/// resolved outcomes or malformed rows.
fn restore_open_trade(row: &db::OpenTradeRow) -> Option<OpenTrade> {
    use rust_decimal::prelude::FromPrimitive;
    let dec = |v: f64| Decimal::from_f64(v).map(|d| d.round_dp(2));
    let direction = match row.direction.as_str() {
        "Long" => Direction::Long,
        "Short" => Direction::Short,
        _ => return None,
    };
    let target = match row.target_1 {
        Some(t) => Some(dec(t)?),
        None => None,
    };
    let mut trade = ShadowTrade::new(direction, dec(row.entry_lo)?, dec(row.entry_hi)?, dec(row.stop)?, target, 1, true);
    match row.outcome.as_str() {
        "pending" => {}
        "entered" => {
            trade.outcome = Outcome::Entered;
            trade.entry_price = Some(dec(row.entry_price?)?);
        }
        _ => return None,
    }
    Some(OpenTrade { db_id: row.id as i64, trade, trust: row.confidence.unwrap_or(0.0), since: row.signal_at })
}

/// Today's stopped-out `(direction, entry)` levels per strategy, from the
/// DB (restart restore for `StrategySlot::stopped`). Malformed rows skipped.
fn stopped_levels_by_strategy(rows: &[db::StoppedRow]) -> HashMap<String, Vec<(Direction, Decimal)>> {
    use rust_decimal::prelude::FromPrimitive;
    let mut out: HashMap<String, Vec<(Direction, Decimal)>> = HashMap::new();
    for r in rows {
        let dir = match r.direction.as_str() {
            "Long" => Direction::Long,
            "Short" => Direction::Short,
            _ => continue,
        };
        if let Some(entry) = Decimal::from_f64(r.entry_lo).map(|d| d.round_dp(2)) {
            out.entry(r.strategy.clone()).or_default().push((dir, entry));
        }
    }
    out
}

/// Newest open trade per strategy (`rows` newest first). Older duplicates
/// (pre-2026-09-29 restarts) are left alone and logged by the caller.
fn restore_slots(rows: &[db::OpenTradeRow]) -> HashMap<String, OpenTrade> {
    let mut out = HashMap::new();
    for row in rows {
        if out.contains_key(&row.strategy) {
            continue;
        }
        if let Some(ot) = restore_open_trade(row) {
            out.insert(row.strategy.clone(), ot);
        }
    }
    out
}

/// One strategy's shadow-trade slot within a symbol's state: its currently
/// open trade, at most one at a time. No per-day lock (removed 2026-09-29,
/// user decision — it came from v1's PDT-era one-trade-per-session rule and
/// futures are PDT-exempt): the slot re-arms as soon as its trade resolves
/// (won/lost/expired — `take_resolved`) or is invalidated, and the strategy
/// may take its next setup immediately, no daily cap. Slots
/// (`ml-model`, `fade-poc`) run fully independent of each other so neither
/// strategy can suppress the other's signals — see
/// `bilore-project-conf/contracts/strategies.md`.
#[derive(Default)]
struct StrategySlot {
    open: Option<OpenTrade>,
    /// `fade-poc` only (2026-09-23): dedup guard for the per-tick live
    /// trigger — skips redundant evaluation when a tick repeats the last
    /// price already checked. Resets for free on session rollover along
    /// with the rest of this slot (`StrategySlot::default()`).
    last_checked_price: Option<Decimal>,
    /// `fade-poc` only: last `NoSetup` reason actually logged, so the
    /// per-tick trigger doesn't spam `monitor.log` with one line per tick —
    /// `risk_params`' confidence (and so the rejection reason) is constant
    /// across an entire period regardless of price, so without this a
    /// restart's backlog replay logged the exact same line thousands of
    /// times in a few seconds (found live 2026-09-23, right after shipping
    /// the per-tick trigger). Only the transition to a genuinely different
    /// reason gets logged now; the NATS publish itself is untouched — still
    /// fires every tick, since the cockpit just wants the freshest state.
    last_logged_reason: Option<String>,
    /// `(direction, entry)` of every trade stopped out this session — that
    /// level is not re-taken in the same direction (2026-09-30, user
    /// decision; both backtests showed immediate re-entries into a level
    /// that just failed as the main source of losses). The other direction
    /// (a retest from the far side) stays allowed. Restored from the DB on
    /// restart (`stopped_levels_by_strategy`), cleared on session rollover.
    stopped: Vec<(Direction, Decimal)>,
}

impl StrategySlot {
    /// Free to take a new setup — no open trade.
    fn is_armed(&self) -> bool {
        self.open.is_none()
    }

    /// Hands back the slot's trade once it's resolved (won/lost/expired) and
    /// re-arms the slot, resetting the per-tick dedup so the very next tick
    /// is evaluated fresh. `None` (slot untouched) while pending/entered.
    fn take_resolved(&mut self) -> Option<OpenTrade> {
        let resolved = matches!(
            self.open.as_ref()?.trade.outcome,
            Outcome::Won | Outcome::Lost | Outcome::Expired
        );
        if !resolved {
            return None;
        }
        self.last_checked_price = None;
        self.last_logged_reason = None;
        let ot = self.open.take()?;
        if ot.trade.outcome == Outcome::Lost {
            self.stopped.push((ot.trade.direction, ot.trade.entry_lo));
        }
        Some(ot)
    }

    /// A setup at a level this strategy was stopped out of today, same direction.
    fn is_blocked(&self, direction: Direction, entry: Decimal) -> bool {
        self.stopped.contains(&(direction, entry))
    }

    /// Cancels a still-`Pending` trade whose strategy direction has flipped
    /// (`shadow_trader::invalidate_on_direction_flip`, 2026-09-25) and
    /// re-arms the slot — the strategy may lock a fresh setup on its next
    /// evaluation. Returns the invalidated trade for persistence/
    /// alerting; `None` (slot untouched) when nothing was pending or the
    /// direction still holds. An `Entered` trade is never touched.
    fn invalidate_on_direction_flip(&mut self, current: Direction) -> Option<OpenTrade> {
        let ot = self.open.as_mut()?;
        if !shadow_trader::invalidate_on_direction_flip(&mut ot.trade, current) {
            return None;
        }
        self.last_checked_price = None;
        self.last_logged_reason = None;
        self.open.take()
    }
}

/// SYS-006: may `slot` create a new setup at `now_ct`? `Ok(false)` when the
/// slot is busy, `Err(block)` when it is armed but a volatility block is on.
fn new_setup_check(slot: &StrategySlot, gate: &VolGate, now_ct: chrono::NaiveDateTime) -> Result<bool, bilore_core::volatility::Block> {
    if !slot.is_armed() {
        return Ok(false);
    }
    gate.may_open(now_ct).map(|()| true)
}

/// Advance `slot`'s open trade on one live trade (fill, stop, target). The
/// volatility gate is deliberately not an input: blocks only stop new
/// setups (user, 2026-10-04).
fn advance_open_trade(slot: &mut StrategySlot, tick_ts: DateTime<Utc>, price: Decimal, tick_size: Decimal, tick_value: Decimal) -> Option<shadow_trader::Transition> {
    let ot = slot.open.as_mut().filter(|ot| ot.sees(tick_ts))?;
    shadow_trader::on_price(&mut ot.trade, price, tick_size, tick_value)
}

/// MON-012: only finished trades with a real outcome go to Telegram.
fn result_goes_to_telegram(outcome: Outcome) -> bool {
    matches!(outcome, Outcome::Won | Outcome::Lost)
}

/// MON-008-R3: `--send-summary [YYYY-MM-DD]` sends that day's summary (today
/// without a date) and exits. `Ok(None)` without the flag.
fn summary_request(args: &[String], today: NaiveDate) -> std::result::Result<Option<NaiveDate>, String> {
    let Some(i) = args.iter().position(|a| a == "--send-summary") else { return Ok(None) };
    match args.get(i + 1).filter(|a| !a.starts_with("--")) {
        None => Ok(Some(today)),
        Some(day) => NaiveDate::parse_from_str(day, "%Y-%m-%d")
            .map(Some)
            .map_err(|e| format!("--send-summary {day}: expected YYYY-MM-DD ({e})")),
    }
}

/// MON-014-R3: the strategies the daily summary lists — the active ones.
const SUMMARY_STRATEGIES: [&str; strategy::ACTIVE.len()] = strategy::ACTIVE;

struct TrainedModel {
    models: Vec<LogisticModel>, // [p_bullish, p_break_vah, p_break_val, p_return_poc]
    quality: ModelQuality,
    means: Array1<f64>,
    stds: Array1<f64>,
}

/// One MON-017 profile fade and its slot.
struct PfSlot {
    cfg: profile_fade::Config,
    slot: StrategySlot,
}

/// MON-017/MON-020: the prior RTH session's profile at every value-area
/// percent a profile fade uses (recorded ticks only) and the day it is from
/// (the overnight range starts at its 15:00).
#[derive(Clone)]
struct PfPrior {
    day: NaiveDate,
    by_pct: Vec<(u64, bilore_ml_rs::poc_anchor::Profile3)>,
}

impl PfPrior {
    fn at(&self, pct: u64) -> Option<bilore_ml_rs::poc_anchor::Profile3> {
        self.by_pct.iter().find(|(p, _)| *p == pct).map(|(_, prof)| *prof)
    }
}

/// Everything the monitor tracks for one symbol, so one process can serve
/// several at once (see module doc comment). Built once at startup (or on
/// a pending-symbol retry) via `init_symbol_state`, then mutated in place
/// each tick.
struct PerSymbolState {
    trained: TrainedModel,
    today_ct: NaiveDate,
    prior: Option<ProfileLevels>,
    prior_hilo: Option<(Decimal, Decimal)>, // (high, low) — see fetch_prior_hilo
    tpo: TpoProfile,
    period_agg: PeriodAggregator,
    bull_count: u32,
    period_count: u32,
    cum_up: f64,
    cum_dn: f64,
    last_completed: Option<PeriodBar>,
    /// Every period that has completed so far today, in order — feeds
    /// `market_structure::find_pivots` for `dist_rally_high`/
    /// `dist_pullback_low` (2026-09-16). By construction this only ever
    /// contains periods strictly before whichever one is about to be
    /// scored (a period is pushed here at the same moment `last_completed`
    /// is set, before the NEXT period has printed any ticks), matching
    /// `features::build_matrices`' `&session[..k]` look-ahead discipline
    /// exactly — same property, live side.
    swing_bars: Vec<bilore_core::market_structure::Bar>,
    last_bar_ts: DateTime<Utc>,
    last_tick_ts: DateTime<Utc>,
    /// This symbol's real contract economics (`bilore_monitor::economics`)
    /// — MNQZ6's shadow trades were computing PnL at MES's $1.25/tick
    /// instead of its own $0.50/tick before this existed (found
    /// 2026-09-22). `tick_value` is also handed to `risk_params` as `f64`.
    tick_size: Decimal,
    tick_value: Decimal,
    /// Process start: ticks before this are startup replay (state only, no
    /// new setups — see `may_signal`).
    live_from: DateTime<Utc>,
    /// `ml-model` slot — the ML pipeline's shadow trade (see `try_signal`).
    ml: StrategySlot,
    /// `fade-poc` slot — the fade-toward-POC rule's shadow trade, assuming
    /// immediate entry (see `try_fade_signal`, `bilore_monitor::fade`).
    fade: StrategySlot,
    /// `fade-poc-fill` slot (2026-09-23) — same direction rule and setup
    /// geometry as `fade`, but requires a real fill (a later tick actually
    /// touching the entry zone) before counting as entered — fully
    /// independent lock/open state, see `strategy::FADE_POC_FILL`'s doc
    /// comment for why this runs alongside `fade` rather than replacing it.
    fade_fill: StrategySlot,
    /// `fade-poc-globex` slot (2026-09-30) — Globex-only fade with a wide
    /// stop, see `bilore_monitor::globex`. Its session runs 17:00 -> 08:30
    /// CT and is NOT reset by the CT-midnight rollover; a trade still open
    /// when the session ends is closed at the mark (`close_at_mark`).
    globex: StrategySlot,
    /// Trading date of the Globex session `globex` belongs to (rows are
    /// stored under it); `None` outside Globex.
    globex_date: Option<NaiveDate>,
    /// The just-finished RTH session's levels for that Globex session.
    globex_prior: Option<ProfileLevels>,
    /// `fade-roll-*` (2026-10-02): rolling 30-min levels fed by EVERY tick
    /// (startup replay included, so the window is warm after a restart) —
    /// see `bilore_monitor::rolling`.
    rolling: RollingLevels,
    /// One slot per `fade-roll-*` window, see `RollSlot`.
    roll: Vec<RollSlot>,
    /// MON-015 market-data outage watch.
    feed: FeedWatch,
    /// `fade-poc-wide` slot (2026-10-12, MON-014): fade-poc-fill's entries,
    /// 80-tick stop / 2R target, RTH only — see `bilore_monitor::wide`.
    wide: StrategySlot,
    /// `fade-priorpoc-2r` slot (2026-10-18, MON-016): fade-poc-wide's entries
    /// against a 60% prior value area, 40-tick stop / 2R target, RTH only,
    /// closed at 15:00 — see `bilore_monitor::priorpoc`.
    priorpoc: StrategySlot,
    /// fade-priorpoc-2r's prior RTH levels (60% value area, recorded ticks
    /// only); `None` = no setups today.
    priorpoc_prior: Option<ProfileLevels>,
    /// Last RTH trade price this session — where an entered fade-priorpoc-2r
    /// trade is closed at 15:00, like the sweep.
    rth_last: Option<Decimal>,
    /// MON-017 profile fades (bilore_monitor::profile_fade), one slot each.
    pf: Vec<PfSlot>,
    pf_prior: Option<PfPrior>,
    /// Today's sweep state per value-area percent (poc_anchor::TodayTracker),
    /// built at the first RTH tick and fed every RTH tick, replay included.
    pf_trackers: Vec<(u64, bilore_ml_rs::poc_anchor::TodayTracker)>,
    /// Volatility gate (bilore-specs SYS-006, 2026-10-04): no NEW setups
    /// during releases, the opens and 30-second spikes. Fed every tick.
    vol: VolGate,
    /// Manual-trading value-area alert (MON-011, 2026-10-07).
    va: VaState,
    /// MON-025 fade-va-alert: the alert as a trade, its session (closed when
    /// it ends) and that session's last price (the close mark).
    va_fade: StrategySlot,
    va_fade_session: Option<va_alert::SessionId>,
    va_fade_mark: Option<Decimal>,
    /// MON-028 half-back-rth (RTH, last 4 periods' half-back).
    hb: HbSlot,
    /// MON-030 burst alert (manual trading).
    burst: BurstState,
}

/// MON-030: the last hour of tick-rule classified ticks (the replay
/// included, so a restart rebuilds it), the last second checked and the
/// 10-minute rest between alerts.
#[derive(Default)]
struct BurstState {
    ticks: std::collections::VecDeque<bilore_core::order_flow::SignedTick>,
    classifier: bilore_core::order_flow::TickRuleClassifier,
    last_sec: i64,
    throttle: burst_alert::Throttle,
}

/// Everything MON-011 tracks for the current RTH or Globex session: the
/// developing profile, the session's 5-min bars (structure), its cumulative
/// tick-rule delta (order flow), the prior 1/5/20-session composites of the
/// same session type (other timeframe) and the once-per-period throttle.
struct VaState {
    profile: va_alert::DevelopingProfile,
    bars: bilore_core::bar_builder::BarBuilder,
    session_bars: Vec<bilore_core::market_structure::Bar>,
    classifier: bilore_core::order_flow::TickRuleClassifier,
    delta: i64,
    composite: Option<(ReferenceProfile, ReferenceProfile, ReferenceProfile)>,
    throttle: va_alert::AlertThrottle,
    last_price: Option<Decimal>,
    /// MON-022 info lines: 30-minute range and the session's large prints.
    tape: va_alert::Tape,
}

impl Default for VaState {
    fn default() -> Self {
        Self {
            profile: va_alert::DevelopingProfile::default(),
            bars: bilore_core::bar_builder::BarBuilder::new(5),
            session_bars: Vec::new(),
            classifier: bilore_core::order_flow::TickRuleClassifier::default(),
            delta: 0,
            composite: None,
            throttle: va_alert::AlertThrottle::default(),
            last_price: None,
            tape: va_alert::Tape::default(),
        }
    }
}

/// MON-011 other timeframe: the prior day/week/month composites of the
/// session's own type (`MESZ6` RTH, `MESZ6-GLOBEX` Globex) before its date.
async fn load_va_composite(
    pool: &PgPool,
    symbol: &str,
    session: &va_alert::SessionId,
) -> Option<(ReferenceProfile, ReferenceProfile, ReferenceProfile)> {
    let sym = match session.kind {
        va_alert::SessionKind::Rth => symbol.to_string(),
        va_alert::SessionKind::Globex => format!("{symbol}-GLOBEX"),
    };
    let mut trio = Vec::with_capacity(3);
    for n in [1, 5, 20] {
        match db::fetch_composite_profile(pool, &sym, session.start.date(), n).await {
            Ok(Some(p)) => trio.push(p),
            Ok(None) => return None,
            Err(e) => {
                tracing::warn!("{symbol}: composite load failed ({sym}, {n} sessions), other timeframe off: {e}");
                return None;
            }
        }
    }
    Some((trio[0], trio[1], trio[2]))
}

/// A `fade-roll-*` strategy's slot plus the window instance it belongs to
/// (`key` = that window's session date while it is in progress, `None`
/// otherwise). A window change closes anything still open at the mark.
struct RollSlot {
    cfg: RollConfig,
    slot: StrategySlot,
    key: Option<NaiveDate>,
}

/// MON-028 half-back-rth: its slot, the RTH day in progress, the reference
/// its open trade was armed on, today's used (reference, direction) pairs,
/// the reference last evaluated and the last RTH price (the 15:00 mark).
#[derive(Default)]
struct HbSlot {
    slot: StrategySlot,
    day: Option<NaiveDate>,
    key: Option<i64>,
    used: Vec<(i64, Direction)>,
    seen: Option<i64>,
    mark: Option<Decimal>,
}

/// Trains fresh from whatever `period_profiles`/`session_profiles`/
/// `historical_bars` data exists right now — matches v1's own convention
/// (`train_model()` retrains every script run, no saved model file). No
/// train/test split here (unlike `train`/`backtest-full`) — this is the
/// live path, not evaluation; use ALL available history.
async fn train(pool: &PgPool, symbol: &str, bridge_from: Option<&str>) -> Result<TrainedModel> {
    let rows = match bridge_from {
        Some(bf) if !bf.is_empty() => {
            tracing::info!("training bridged: {symbol} + {bf}");
            ml_db::load_periods_bridged(pool, symbol, bf).await?
        }
        _ => ml_db::load_periods(pool, symbol).await?,
    };
    // Session count, not raw row count — a real floor. 20 PERIOD rows is
    // only ~1.5 trading days; MNQZ6 crossed that within days of its own
    // historical_bars backfill catching up and produced a degenerate model
    // (z-scores in the billions, probabilities pinned at 0/1 — see
    // model-analysis.md's MNQZ6 Backlog entry, 2026-09-16). `bilore-ml-rs`'s
    // own CLAUDE.md already documents "30+ sessions" as the real usability
    // floor; this enforces it instead of a magic row count that varies with
    // periods-per-day.
    let session_count = rows.iter().map(|r| r.date).collect::<std::collections::HashSet<_>>().len();
    anyhow::ensure!(session_count >= 30, "not enough real-volume sessions to train ({session_count}, need 30+)");

    let (mut x, y) = features::build_matrices(&rows);
    let (means, stds) = features::standardize(&mut x);
    let cfg = ModelConfig::default();

    let models: Vec<LogisticModel> =
        (0..features::N_TARGETS).map(|t| LogisticModel::train(&x, &y.column(t).to_owned(), &cfg)).collect();

    let degenerate = |t: usize| {
        let s: f64 = y.column(t).sum();
        s == 0.0 || s == y.nrows() as f64
    };
    let quality = ModelQuality {
        p_bullish: !degenerate(0),
        p_break_vah: !degenerate(1),
        p_break_val: !degenerate(2),
    };

    tracing::info!("trained on {} period rows for {symbol}", rows.len());
    Ok(TrainedModel { models, quality, means, stds })
}

/// Most recent PRIOR session's POC/VAH/VAL — the only reference levels
/// used, matching the look-ahead fix already applied to `bilore-ml-rs`.
/// Falls back to `bridge_from`'s last session when `symbol` has none of
/// its own yet (a freshly-rolled contract's first day) — same rationale
/// as `load_periods_bridged`: front-month ES/MES contracts trade at nearly
/// the same price, so the just-expired contract's last close is a
/// reasonable stand-in for one day rather than generating no signal at all.
async fn fetch_prior_session(
    pool: &PgPool,
    symbol: &str,
    before: NaiveDate,
    bridge_from: Option<&str>,
) -> Result<Option<ProfileLevels>> {
    // Prefer the profile built from the recorded ticks (2026-10-02): the
    // session_profiles row can be an incomplete live upsert until the next
    // morning's backfill — see bilore_monitor::levels.
    if let Some((day, rows, first, last, minutes)) = db::last_rth_volume_profile(pool, symbol, before).await? {
        if let Some(levels) = levels::rth_levels_from_ticks(&rows, first, last, minutes) {
            tracing::info!("{symbol}: prior RTH {day} from ticks — POC {} VAH {} VAL {}", levels.poc, levels.vah, levels.val);
            return Ok(Some(levels));
        }
        tracing::warn!("{symbol}: RTH {day} not fully recorded ({first}-{last}, {minutes}/390 minutes) — using session_profiles");
    }
    async fn query(pool: &PgPool, symbol: &str, before: NaiveDate) -> Result<Option<(Decimal, Decimal, Decimal)>> {
        Ok(sqlx::query_as(
            "SELECT poc, vah, val FROM session_profiles WHERE symbol = $1 AND date < $2 ORDER BY date DESC LIMIT 1",
        )
        .bind(symbol)
        .bind(before)
        .fetch_optional(pool)
        .await?)
    }

    let row = match query(pool, symbol, before).await? {
        Some(row) => Some(row),
        None => match bridge_from {
            Some(bf) if !bf.is_empty() => query(pool, bf, before).await?,
            _ => None,
        },
    };

    Ok(row.map(|(poc, vah, val)| ProfileLevels { poc, vah, val, ib_high: None, ib_low: None }))
}

/// MON-016: the prior RTH session's levels with a `pct`% value area, from
/// the recorded ticks only — no `session_profiles` fallback (that row is
/// the 70% value area, and the sweep only used fully recorded sessions).
async fn fetch_prior_rth_pct(pool: &PgPool, symbol: &str, before: NaiveDate, pct: u64) -> Result<Option<ProfileLevels>> {
    let Some((day, rows, first, last, minutes)) = db::last_rth_volume_profile(pool, symbol, before).await? else {
        tracing::warn!("{symbol}: no recorded prior RTH — no {} setups", strategy::FADE_PRIORPOC_2R);
        return Ok(None);
    };
    let levels = levels::rth_levels_from_ticks_pct(&rows, first, last, minutes, pct);
    match &levels {
        Some(l) => tracing::info!("{symbol}: prior RTH {day} {pct}% value area — POC {} VAH {} VAL {}", l.poc, l.vah, l.val),
        None => tracing::warn!("{symbol}: RTH {day} not fully recorded ({first}-{last}, {minutes}/390 minutes) — no {} setups", strategy::FADE_PRIORPOC_2R),
    }
    Ok(levels)
}

/// MON-017: the prior RTH profile at 60% and 70% from a fully recorded
/// session's ticks, else `None` (no profile-fade setups that day).
async fn fetch_pf_prior(pool: &PgPool, symbol: &str, before: NaiveDate) -> Result<Option<PfPrior>> {
    let Some((day, rows, first, last, minutes)) = db::last_rth_volume_profile(pool, symbol, before).await? else { return Ok(None) };
    let at = |pct| {
        levels::rth_levels_from_ticks_pct(&rows, first, last, minutes, pct)
            .map(|l| bilore_ml_rs::poc_anchor::Profile3 { poc: l.poc, vah: l.vah, val: l.val })
    };
    let by_pct: Option<Vec<_>> = profile_fade::va_pcts().into_iter().map(|pct| at(pct).map(|p| (pct, p))).collect();
    let prior = by_pct.map(|by_pct| PfPrior { day, by_pct });
    match &prior {
        Some(p) => {
            let vas: Vec<String> = p.by_pct.iter().map(|(pct, l)| format!("{pct}% VA {}-{}", l.val, l.vah)).collect();
            tracing::info!("{symbol}: profile fades prior RTH {day} — POC {} — {}", p.by_pct[0].1.poc, vas.join(", "));
        }
        None => tracing::warn!("{symbol}: RTH {day} not fully recorded ({first}-{last}, {minutes}/390 minutes) — no profile-fade setups"),
    }
    Ok(prior)
}

/// Prior session's own RTH high/low (2026-09-16) — same "most recent
/// session before `before`, with `bridge_from` fallback" shape as
/// `fetch_prior_session`, but from `historical_bars` since neither
/// `session_profiles` (no high/low column) nor `tpo_bars` (only 7 days of
/// real history — checked, not enough) has it. Feeds
/// `predict::LivePeriodInput::ref_high`/`ref_low` — see `features.rs`'s
/// doc comment on `bilore-ml-rs` for why these are a different kind of
/// feature from `prior_poc`/`vah`/`val`, not just more of the same.
async fn fetch_prior_hilo(
    pool: &PgPool,
    symbol: &str,
    before: NaiveDate,
    bridge_from: Option<&str>,
) -> Result<Option<(Decimal, Decimal)>> {
    async fn query(pool: &PgPool, symbol: &str, before: NaiveDate) -> Result<Option<(Decimal, Decimal)>> {
        let date: Option<NaiveDate> = sqlx::query_scalar(
            "SELECT date FROM session_profiles WHERE symbol = $1 AND date < $2 ORDER BY date DESC LIMIT 1",
        )
        .bind(symbol)
        .bind(before)
        .fetch_optional(pool)
        .await?;
        let Some(date) = date else { return Ok(None) };

        let row: Option<(Option<Decimal>, Option<Decimal>)> = sqlx::query_as(
            r#"
            SELECT MAX(high)::float8::numeric, MIN(low)::float8::numeric
            FROM historical_bars
            WHERE symbol = $1
              AND (ts AT TIME ZONE 'America/Chicago')::date = $2
              AND (ts AT TIME ZONE 'America/Chicago')::time >= TIME '08:30:00'
              AND (ts AT TIME ZONE 'America/Chicago')::time <  TIME '15:00:00'
            "#,
        )
        .bind(symbol)
        .bind(date)
        .fetch_optional(pool)
        .await?;
        Ok(row.and_then(|(h, l)| h.zip(l)))
    }

    let result = match query(pool, symbol, before).await? {
        Some(r) => Some(r),
        None => match bridge_from {
            Some(bf) if !bf.is_empty() => query(pool, bf, before).await?,
            _ => None,
        },
    };
    Ok(result)
}

async fn init_symbol_state(pool: &PgPool, symbol: &str, bridge_from: Option<&str>, today_ct: NaiveDate) -> Result<PerSymbolState> {
    let trained = train(pool, symbol, bridge_from).await?;
    let prior = fetch_prior_session(pool, symbol, today_ct, bridge_from).await?;
    let prior_hilo = fetch_prior_hilo(pool, symbol, today_ct, bridge_from).await?;
    let start = Utc::now() - ChronoDuration::hours(12);
    let (tick_size, tick_value) = bilore_monitor::economics::tick_economics(symbol);
    let open_rows = db::fetch_open_trades(pool, today_ct, symbol).await?;
    let mut restored = restore_slots(&open_rows);
    if open_rows.len() > restored.len() {
        tracing::warn!("{symbol}: {} open rows today, restored {} (newest per strategy)", open_rows.len(), restored.len());
    }
    let mut stopped = stopped_levels_by_strategy(&db::fetch_stopped_levels(pool, today_ct, symbol).await?);
    let mut slot = |slug: &str| StrategySlot {
        open: restored.remove(slug),
        stopped: stopped.remove(slug).unwrap_or_default(),
        ..StrategySlot::default()
    };
    let (ml, fade, fade_fill) = (slot(strategy::ML_MODEL), slot(strategy::FADE_POC), slot(strategy::FADE_POC_FILL));
    let wide = slot(strategy::FADE_POC_WIDE);
    let priorpoc = slot(strategy::FADE_PRIORPOC_2R);
    let pf: Vec<PfSlot> = profile_fade::configs().into_iter().map(|cfg| PfSlot { cfg, slot: slot(cfg.slug) }).collect();
    for p in &pf {
        if let Some(ot) = &p.slot.open {
            tracing::info!("{symbol}: restored open [{}] trade #{} ({:?})", p.cfg.slug, ot.db_id, ot.trade.outcome);
        }
    }

    // fade-poc-globex rows live under their Globex session's trading date
    // (the next trading day after 17:00), not necessarily today_ct.
    let now_local = Utc::now().with_timezone(&Chicago).naive_local();
    let in_globex = globex::globex_session(now_local);
    let gdate = in_globex.unwrap_or(today_ct);
    let mut g_open = restore_slots(&db::fetch_open_trades(pool, gdate, symbol).await?);
    let mut g_stopped = stopped_levels_by_strategy(&db::fetch_stopped_levels(pool, gdate, symbol).await?);
    let globex_slot = StrategySlot {
        open: g_open.remove(strategy::FADE_POC_GLOBEX),
        stopped: g_stopped.remove(strategy::FADE_POC_GLOBEX).unwrap_or_default(),
        ..StrategySlot::default()
    };
    // Restored open trade outside Globex (down across 08:30): keep its date
    // so the first live tick closes it at the mark.
    let globex_date = if in_globex.is_some() || globex_slot.open.is_some() { Some(gdate) } else { None };
    let globex_prior = match globex_date {
        Some(d) => fetch_prior_session(pool, symbol, d, bridge_from).await?,
        None => None,
    };
    if let Some(ot) = &globex_slot.open {
        tracing::info!("{symbol}: restored open [{}] trade #{} ({:?})", strategy::FADE_POC_GLOBEX, ot.db_id, ot.trade.outcome);
    }

    // fade-roll-*: keep the open trade of the window in progress, expire
    // anything left over from a window that ended while we were down.
    let mut roll = Vec::new();
    for cfg in rolling::configs() {
        let key = (rolling::window_of(now_local.time()) == Some(cfg.window)).then(|| rolling::session_date(now_local));
        let mut slot = StrategySlot::default();
        for row in db::fetch_open_trades_for_strategy(pool, symbol, cfg.slug).await? {
            let Some(mut ot) = restore_open_trade(&row) else { continue };
            if Some(row.session_date) == key && slot.open.is_none() {
                tracing::info!("{symbol}: restored open [{}] trade #{} ({:?})", cfg.slug, ot.db_id, ot.trade.outcome);
                slot.open = Some(ot);
            } else if shadow_trader::close(&mut ot.trade) {
                tracing::warn!("{symbol}: expiring stale open [{}] trade #{} from {}", cfg.slug, ot.db_id, row.session_date);
                db::update_shadow_trade_v2(pool, ot.db_id, &ot.trade).await?;
            }
        }
        if let Some(date) = key {
            let mut stopped = stopped_levels_by_strategy(&db::fetch_stopped_levels(pool, date, symbol).await?);
            slot.stopped = stopped.remove(cfg.slug).unwrap_or_default();
        }
        roll.push(RollSlot { cfg, slot, key });
    }
    // MON-028 half-back-rth: keep today's RTH open trade (with the reference
    // it was armed on), expire anything older; rebuild today's used pairs.
    let hb_day = half_back::in_window(now_local.time()).then(|| now_local.date());
    let mut hb = HbSlot { day: hb_day, ..HbSlot::default() };
    for row in db::fetch_open_trades_for_strategy(pool, symbol, strategy::HALF_BACK_RTH).await? {
        let Some(mut ot) = restore_open_trade(&row) else { continue };
        if Some(row.session_date) == hb_day && hb.slot.open.is_none() {
            hb.key = Some(half_back::key_at(ot.since.with_timezone(&Chicago).naive_local()));
            tracing::info!("{symbol}: restored open [{}] trade #{} ({:?})", strategy::HALF_BACK_RTH, ot.db_id, ot.trade.outcome);
            hb.slot.open = Some(ot);
        } else if shadow_trader::close(&mut ot.trade) {
            tracing::warn!("{symbol}: expiring stale open [{}] trade #{} from {}", strategy::HALF_BACK_RTH, ot.db_id, row.session_date);
            db::update_shadow_trade_v2(pool, ot.db_id, &ot.trade).await?;
        }
    }
    if let Some(day) = hb_day {
        let signals: Vec<(Direction, chrono::NaiveDateTime)> = db::fetch_signals(pool, day, symbol, strategy::HALF_BACK_RTH)
            .await?
            .into_iter()
            .filter_map(|(dir, at)| {
                let d = match dir.as_str() {
                    "Long" => Direction::Long,
                    "Short" => Direction::Short,
                    _ => return None,
                };
                Some((d, at.with_timezone(&Chicago).naive_local()))
            })
            .collect();
        hb.used = half_back::used_from_signals(&signals);
    }
    // MON-025 fade-va-alert: keep the newest open trade with the session it
    // was opened in; the first live tick after that session closes it.
    let mut va_fade = StrategySlot::default();
    let mut va_fade_session = None;
    for row in db::fetch_open_trades_for_strategy(pool, symbol, strategy::FADE_VA_ALERT).await? {
        let Some(ot) = restore_open_trade(&row) else { continue };
        if va_fade.open.is_none() {
            va_fade_session = va_alert::session_of(ot.since.with_timezone(&Chicago).naive_local());
            tracing::info!("{symbol}: restored open [{}] trade #{} ({:?})", strategy::FADE_VA_ALERT, ot.db_id, ot.trade.outcome);
            va_fade.open = Some(ot);
        } else {
            let mut ot = ot;
            if shadow_trader::close(&mut ot.trade) {
                tracing::warn!("{symbol}: expiring extra open [{}] trade #{}", strategy::FADE_VA_ALERT, ot.db_id);
                db::update_shadow_trade_v2(pool, ot.db_id, &ot.trade).await?;
            }
        }
    }
    for (slug, s) in [(strategy::ML_MODEL, &ml), (strategy::FADE_POC, &fade), (strategy::FADE_POC_FILL, &fade_fill), (strategy::FADE_POC_WIDE, &wide), (strategy::FADE_PRIORPOC_2R, &priorpoc)] {
        if let Some(ot) = &s.open {
            tracing::info!("{symbol}: restored open [{slug}] trade #{} ({:?})", ot.db_id, ot.trade.outcome);
        }
    }
    Ok(PerSymbolState {
        trained,
        today_ct,
        prior,
        prior_hilo,
        tpo: TpoProfile::new(symbol.to_string(), rth_session_config()),
        period_agg: PeriodAggregator::new(rth_session_config()),
        bull_count: 0,
        period_count: 0,
        cum_up: 0.0,
        cum_dn: 0.0,
        last_completed: None,
        swing_bars: Vec::new(),
        last_bar_ts: start,
        last_tick_ts: start,
        tick_size,
        tick_value,
        live_from: Utc::now(),
        ml,
        fade,
        fade_fill,
        globex: globex_slot,
        globex_date,
        globex_prior,
        rolling: RollingLevels::default(),
        roll,
        vol: VolGate::new(load_vol_baseline(pool, symbol, today_ct).await, None),
        va: VaState::default(),
        va_fade,
        va_fade_session,
        va_fade_mark: None,
        hb,
        burst: BurstState::default(),
        wide,
        priorpoc,
        priorpoc_prior: fetch_prior_rth_pct(pool, symbol, today_ct, priorpoc::VA_PCT).await?,
        rth_last: None,
        pf,
        pf_prior: fetch_pf_prior(pool, symbol, today_ct).await?,
        pf_trackers: Vec::new(),
        feed: FeedWatch::default(),
    })
}

/// SYS-006 baseline: the 30-second ranges of ~the prior 20 sessions (28
/// calendar days before `today_ct`). A failed load leaves the spike check
/// off (empty baseline) — release and open windows still apply.
async fn load_vol_baseline(pool: &PgPool, symbol: &str, today_ct: NaiveDate) -> Baseline {
    let day_start = |d: NaiveDate| {
        d.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(Chicago).earliest().map(|t| t.with_timezone(&Utc))
    };
    let (Some(from), Some(to)) = (day_start(today_ct - ChronoDuration::days(28)), day_start(today_ct)) else {
        return Baseline::default();
    };
    match db::fetch_range_samples(pool, symbol, from, to).await {
        Ok(samples) => {
            tracing::info!("{symbol}: volatility baseline from {} 30-s samples", samples.len());
            Baseline::build(&samples)
        }
        Err(e) => {
            tracing::error!("{symbol}: volatility baseline load failed, spike check off: {e}");
            Baseline::default()
        }
    }
}

/// SYS-006: the week's high-impact US releases from the ForexFactory feed
/// (parser shared with bilore-cockpit, `bilore_core::news`).
async fn fetch_calendar(http: &reqwest::Client) -> Result<Vec<Release>> {
    let xml = http
        .get(news::FEED_URL)
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    Ok(news::try_parse_events(&xml)?
        .into_iter()
        .map(|e| Release { name: e.name, at: e.time_ct.naive_local() })
        .collect())
}

/// SYS-006 for one slot: `true` when it may create a setup now. A block is
/// logged once per reason (shares `last_logged_reason` with the NoSetup log).
fn gate_allows(slot: &mut StrategySlot, gate: &VolGate, now_ct: chrono::NaiveDateTime, symbol: &str, slug: &str) -> bool {
    match new_setup_check(slot, gate, now_ct) {
        Ok(armed) => armed,
        Err(block) => {
            let why = block.to_string();
            if slot.last_logged_reason.as_deref() != Some(why.as_str()) {
                tracing::info!("{symbol}: [{slug}] setup skipped — {why}");
                slot.last_logged_reason = Some(why);
            }
            false
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();

    let log_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("logs/monitor.log");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Ok(log_file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(log_file))
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".parse().unwrap()),
            )
            .try_init();
    }

    let primary_symbol = std::env::var("SYMBOL").unwrap_or_else(|_| "MESU6".to_string());
    let mut registered: Vec<String> = std::env::var("SYMBOLS")
        .ok()
        .map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    if !registered.contains(&primary_symbol) {
        registered.insert(0, primary_symbol.clone());
    }
    let bridge_from_env = std::env::var("BRIDGE_FROM_SYMBOL").ok().filter(|s| !s.is_empty());
    // BRIDGE_FROM_SYMBOL describes the primary symbol's own just-expired
    // contract (e.g. MESU6 for MESZ6) — it has no meaning for any other
    // registered symbol, so it must not be handed to them.
    let bridge_from_for = |symbol: &str| -> Option<String> {
        if symbol == primary_symbol { bridge_from_env.clone() } else { None }
    };

    let db_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://bilore:bilore@localhost:5432/bilore".to_string());
    let bot_token = std::env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default();
    let chat_id = std::env::var("TELEGRAM_CHAT_ID").unwrap_or_default();
    if bot_token.is_empty() || chat_id.is_empty() {
        tracing::warn!("TELEGRAM_BOT_TOKEN/TELEGRAM_CHAT_ID not set — alerts will be logged only, not sent");
    }

    let pool = PgPoolOptions::new().max_connections(3 + registered.len() as u32).connect(&db_url).await?;
    let http = reqwest::Client::new();

    // Summary scope = roots of the symbols this process trades (SYMBOLS),
    // so it follows the MES-only decision (2026-09-29) automatically.
    let summary_root_names: Vec<String> = {
        let mut r: Vec<String> =
            registered.iter().filter_map(|s| bilore_core::instrument::futures_root(s)).map(str::to_string).collect();
        r.sort();
        r.dedup();
        r
    };
    let summary_roots: Vec<&str> = summary_root_names.iter().map(String::as_str).collect();

    // MON-008-R3: `bilore-monitor --send-summary [YYYY-MM-DD]` sends one
    // summary and exits, without starting the monitor.
    let args: Vec<String> = std::env::args().collect();
    if let Some(day) = summary_request(&args, Utc::now().with_timezone(&Chicago).date_naive()).map_err(anyhow::Error::msg)? {
        send_daily_summary(&pool, &http, &bot_token, &chat_id, day, &summary_roots).await;
        tracing::info!("daily summary for {day} sent on request");
        return Ok(());
    }

    let nats_url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".to_string());
    let nats = match async_nats::connect(&nats_url).await {
        Ok(nc) => {
            let _ = EXEC_NATS.set(nc.clone()); // MON-021 order intents
            Some(nc)
        }
        Err(e) => {
            tracing::warn!("NATS connect failed ({e}) — live model state won't be published");
            None
        }
    };

    let risk_cfg = RiskConfig::default();
    let setup_cfg = TradeSetupConfig::default();
    let flip_buffer_ticks = flip_buffer_ticks(std::env::var("FADE_FLIP_BUFFER_TICKS").ok().as_deref());
    tracing::info!("fade flip buffer: {flip_buffer_ticks} ticks past prior POC");

    let today_ct0 = Utc::now().with_timezone(&Chicago).date_naive();
    let mut states: HashMap<String, PerSymbolState> = HashMap::new();
    let mut pending: Vec<String> = Vec::new();
    for symbol in &registered {
        let bf = bridge_from_for(symbol);
        match init_symbol_state(&pool, symbol, bf.as_deref(), today_ct0).await {
            Ok(s) => {
                tracing::info!("{symbol} ready, prior_session={}", s.prior.is_some());
                states.insert(symbol.clone(), s);
            }
            Err(e) => {
                tracing::warn!("{symbol} not ready yet ({e}) — will retry periodically");
                pending.push(symbol.clone());
            }
        }
    }
    anyhow::ensure!(
        !states.is_empty() || !pending.is_empty(),
        "SYMBOLS/SYMBOL resolved to no symbols to monitor"
    );
    tracing::info!(
        "bilore-monitor started (ML pipeline), registered={:?}, ready={:?}, pending={:?}",
        registered,
        states.keys().collect::<Vec<_>>(),
        pending
    );

    let mut last_pending_retry = Utc::now();
    // In-memory only: a restart inside the 15:00–16:00 CT window re-sends.
    let mut last_summary: Option<NaiveDate> = None;
    // SYS-006 news calendar: refreshed every 15 min (the feed rate-limits
    // bursts). A failed fetch keeps the last good week; until the first
    // success every gate runs without releases (entries continue, warned).
    let (cal_tx, mut cal_rx) = tokio::sync::watch::channel::<Option<Vec<Release>>>(None);
    {
        let http = http.clone();
        tokio::spawn(async move {
            loop {
                match fetch_calendar(&http).await {
                    Ok(cal) => {
                        tracing::info!("news calendar: {} high-impact US releases this week", cal.len());
                        cal_tx.send_replace(Some(cal));
                    }
                    Err(e) => tracing::warn!("{CALENDAR_UNAVAILABLE}: {e}"),
                }
                tokio::time::sleep(Duration::from_secs(15 * 60)).await;
            }
        });
    }

    let mut tick_interval = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick_interval.tick().await;

        // MON-008 (back on 2026-10-08): weekdays 15:00-16:00 CT.
        if let Some(day) = daily_summary::summary_due(Utc::now(), last_summary) {
            last_summary = Some(day);
            send_daily_summary(&pool, &http, &bot_token, &chat_id, day, &summary_roots).await;
        }

        if cal_rx.has_changed().unwrap_or(false) {
            let cal = cal_rx.borrow_and_update().clone();
            for state in states.values_mut() {
                state.vol.set_calendar(cal.clone());
            }
        }

        if !pending.is_empty() && (Utc::now() - last_pending_retry) >= ChronoDuration::seconds(60) {
            last_pending_retry = Utc::now();
            let today_ct = Utc::now().with_timezone(&Chicago).date_naive();
            let mut still_pending = Vec::new();
            for symbol in pending.drain(..) {
                let bf = bridge_from_for(&symbol);
                match init_symbol_state(&pool, &symbol, bf.as_deref(), today_ct).await {
                    Ok(mut s) => {
                        tracing::info!("{symbol} now has enough data — activating");
                        s.vol.set_calendar(cal_rx.borrow().clone());
                        states.insert(symbol, s);
                    }
                    Err(_) => still_pending.push(symbol),
                }
            }
            pending = still_pending;
        }

        for (symbol, state) in states.iter_mut() {
            let bf = bridge_from_for(symbol);
            let now_ct = Utc::now().with_timezone(&Chicago).date_naive();
            if now_ct != state.today_ct {
                if let Some(mut ot) = state.ml.open.take() {
                    if shadow_trader::close(&mut ot.trade) {
                        let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                        sound::play(sound::AlertKind::Expired);
                        if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, strategy::ML_MODEL, &ot.trade, ot.trust)).await;
                        }
                    }
                }
                if let Some(mut ot) = state.fade.open.take() {
                    if shadow_trader::close(&mut ot.trade) {
                        let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                        sound::play(sound::AlertKind::Expired);
                        if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, strategy::FADE_POC, &ot.trade, ot.trust)).await;
                        }
                    }
                }
                if let Some(mut ot) = state.fade_fill.open.take() {
                    if shadow_trader::close(&mut ot.trade) {
                        let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                        sound::play(sound::AlertKind::Expired);
                        if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, strategy::FADE_POC_FILL, &ot.trade, ot.trust)).await;
                        }
                    }
                }
                state.today_ct = now_ct;
                state.prior = fetch_prior_session(&pool, symbol, now_ct, bf.as_deref()).await.unwrap_or(None);
                state.prior_hilo = fetch_prior_hilo(&pool, symbol, now_ct, bf.as_deref()).await.unwrap_or(None);
                state.tpo = TpoProfile::new(symbol.clone(), rth_session_config());
                state.period_agg = PeriodAggregator::new(rth_session_config());
                state.bull_count = 0;
                state.period_count = 0;
                state.cum_up = 0.0;
                state.cum_dn = 0.0;
                state.last_completed = None;
                state.swing_bars.clear();
                if let Some(mut ot) = state.wide.open.take() {
                    if shadow_trader::close(&mut ot.trade) {
                        let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                        if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, strategy::FADE_POC_WIDE, &ot.trade, ot.trust)).await;
                        }
                    }
                }
                state.ml = StrategySlot::default();
                state.fade = StrategySlot::default();
                state.fade_fill = StrategySlot::default();
                state.wide = StrategySlot::default();
                // fade-priorpoc-2r normally closed at 15:00; anything left
                // (down across the close) expires.
                if let Some(mut ot) = state.priorpoc.open.take() {
                    if shadow_trader::close(&mut ot.trade) {
                        let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                    }
                }
                state.priorpoc = StrategySlot::default();
                state.priorpoc_prior = fetch_prior_rth_pct(&pool, symbol, now_ct, priorpoc::VA_PCT).await.unwrap_or(None);
                state.rth_last = None;
                for p in &mut state.pf {
                    if let Some(mut ot) = p.slot.open.take() {
                        if shadow_trader::close(&mut ot.trade) {
                            let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                        }
                    }
                    p.slot = StrategySlot::default();
                }
                state.pf_prior = fetch_pf_prior(&pool, symbol, now_ct).await.unwrap_or(None);
                state.pf_trackers.clear();
                state.vol.set_baseline(load_vol_baseline(&pool, symbol, now_ct).await);
                match train(&pool, symbol, bf.as_deref()).await {
                    Ok(t) => state.trained = t,
                    Err(e) => tracing::error!("{symbol}: retrain failed, keeping yesterday's model: {e}"),
                }
                tracing::info!("{symbol}: session rollover -> {now_ct}");
            }

            if let Ok(bars) = db::poll_new_bars(&pool, symbol, state.last_bar_ts).await {
                if let Some(last) = bars.last() {
                    state.last_bar_ts = last.ts;
                }
            }

            let ticks = match db::poll_new_ticks(&pool, symbol, state.last_tick_ts).await {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!("{symbol}: poll_new_ticks failed: {e}");
                    continue;
                }
            };

            // MON-015: market-data outage watch on the newest recorded trade.
            let latest = ticks.last().map_or(state.last_tick_ts, |t| t.ts);
            let now_local = Utc::now().with_timezone(&Chicago).naive_local();
            if let Some(notice) = state.feed.check(now_local, Some(latest.with_timezone(&Chicago).naive_local())) {
                let text = match notice {
                    FeedNotice::Down { since, minutes } => telegram::feed_down_message(symbol, since, minutes),
                    FeedNotice::Back { since, minutes } => telegram::feed_back_message(symbol, since, minutes),
                };
                tracing::warn!("{symbol}: {notice:?}");
                notify(&http, &bot_token, &chat_id, &text).await;
            }

            for tick in &ticks {
                state.last_tick_ts = tick.ts;
                state.tpo.add_trade(tick.price, tick.size.max(0) as u64, tick.ts);
                let tick_ct = tick.ts.with_timezone(&Chicago).naive_local();
                // snapshots use completed periods only, so feeding this tick
                // first can't leak it into this tick's own decision
                state.rolling.on_tick(tick_ct, tick.price, tick.size.max(0) as u64);

                // SYS-006 volatility gate: every tick feeds the 30-second
                // window; block changes are announced on live ticks only
                // (the startup replay must not re-send old notices).
                state.vol.on_tick(tick_ct, tick.price);
                if may_signal(tick.ts, state.live_from) {
                    if let Some(notice) = state.vol.update(tick_ct) {
                        let text = match &notice {
                            Notice::Started { block, until } => telegram::volatility_started_message(symbol, block, until),
                            Notice::Ended { block } => telegram::volatility_over_message(symbol, block),
                        };
                        // SYS-006-R8 / MON-012: logged, not sent to Telegram.
                        tracing::info!("{symbol}: {}", text.replace("<b>", "").replace("</b>", ""));
                    }
                }

                // Direction-flip invalidation (2026-09-25), before the fill
                // check below so a flipped setup can't fill on this tick:
                // both fade slots' direction is live price vs prior POC,
                // with a flip buffer so chop at the POC doesn't cancel and
                // re-lock every few ticks (fade::fade_flipped).
                if let Some(prior) = state.prior {
                    let buffer = flip_buffer_ticks * state.tick_size;
                    let dir = fade::fade_direction(tick.price, prior.poc);
                    for (slot, slug) in [
                        (&mut state.fade, strategy::FADE_POC),
                        (&mut state.fade_fill, strategy::FADE_POC_FILL),
                        (&mut state.wide, strategy::FADE_POC_WIDE),
                    ] {
                        let Some(held) = slot.open.as_ref().filter(|ot| ot.sees(tick.ts)).map(|ot| ot.trade.direction) else { continue };
                        if !fade::fade_flipped(held, tick.price, prior.poc, buffer) {
                            continue;
                        }
                        if let Some(ot) = slot.invalidate_on_direction_flip(dir) {
                            let why = format!(
                                "price {} crossed prior POC {} by more than {flip_buffer_ticks} ticks — fade now {}",
                                tick.price, prior.poc, dir_upper(dir)
                            );
                            report_invalidated(&pool, symbol, slug, &ot, &why).await;
                        }
                    }
                }

                // MON-025 fade-va-alert: the session's last price is the close
                // mark; the first live tick after the session closes the trade.
                if let Some(sess) = state.va_fade_session {
                    if !va_alert::session_over(sess, tick_ct) {
                        state.va_fade_mark = Some(tick.price);
                    } else if may_signal(tick.ts, state.live_from) {
                        let mark = state.va_fade_mark.unwrap_or(tick.price);
                        if let Some(mut ot) = state.va_fade.open.take() {
                            if shadow_trader::close_at_mark(&mut ot.trade, mark, state.tick_size, state.tick_value) {
                                let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                                tracing::info!("{symbol}: [{}] #{} closed at the session end ({mark})", strategy::FADE_VA_ALERT, ot.db_id);
                            }
                        }
                        state.va_fade = StrategySlot::default();
                        state.va_fade_session = None;
                        state.va_fade_mark = None;
                    }
                }

                // MON-011 value-area alert: every tick builds the session's
                // profile, 5-min bars and delta (the startup replay warms
                // them up); alerts go out on live ticks only.
                let prev_session = state.va.profile.session;
                state.va.profile.on_trade(tick_ct, tick.price, tick.size.max(0) as u64);
                if state.va.profile.session != prev_session {
                    let session = state.va.profile.session;
                    state.va = VaState { profile: state.va.profile.clone(), throttle: state.va.throttle.clone(), ..VaState::default() };
                    if let Some(s) = session {
                        state.va.composite = load_va_composite(&pool, symbol, &s).await;
                        tracing::info!("{symbol}: value-area alert tracking {:?} session from {} (other timeframe {})", s.kind, s.start, if state.va.composite.is_some() { "loaded" } else { "unavailable" });
                    }
                }
                if state.va.profile.session.is_some() && va_alert::session_of(tick_ct) == state.va.profile.session {
                    if let Some(bar) = state.va.bars.on_tick(tick) {
                        state.va.session_bars.push(bar);
                    }
                    let side = state.va.classifier.classify(tick.price);
                    state.va.delta += match side {
                        bilore_core::order_flow::Side::Buy => tick.size,
                        bilore_core::order_flow::Side::Sell => -tick.size,
                    };
                    state.va.tape.on_trade(tick_ct, tick.price, tick.size, side);
                    if let Some(poc) = state.va.profile.volume.poc() {
                        state.va.throttle.observe(tick.price, poc);
                    }
                    if may_signal(tick.ts, state.live_from) && state.va.last_price != Some(tick.price) {
                        state.va.last_price = Some(tick.price);
                        let structure = bilore_core::market_structure::structure_direction(
                            &bilore_core::market_structure::analyze_structure(&state.va.session_bars, Some(tick.price), 3),
                        );
                        let otf = state.va.composite.as_ref().and_then(|(d, w, m)| inventory::participant_view(d, w, m, tick.price).lean);
                        let factors = va_alert::Factors { structure, delta: state.va.delta, otf };
                        if let Some(alert) = va_alert::evaluate(&state.va.profile, tick_ct, tick.price, &factors, state.tick_size) {
                            if state.va.throttle.should_send(&alert) {
                                let text = va_alert::render_profile(&state.va.profile.volume, alert.vah, alert.poc, alert.val, alert.price, state.tick_size, 24);
                                let mut msg = telegram::va_alert_message(symbol, &alert, &state.va.tape.context(tick_ct), &text);
                                if let Err(block) = state.vol.may_open(tick_ct) {
                                    msg.push_str(&format!("\n⚠️ {block} — the strategies take no new setups right now"));
                                }
                                tracing::info!("{symbol}: value-area alert {:?} fade {:?} at {}, other timeframe {:?}, {}/3 aligned", alert.side, alert.fade, alert.price, alert.otf, alert.agreeing());
                                notify(&http, &bot_token, &chat_id, &msg).await;
                                sound::play(sound::AlertKind::ValueArea);
                                // MON-025: the same alert as a shadow trade.
                                if strategy::is_active(strategy::FADE_VA_ALERT)
                                    && gate_allows(&mut state.va_fade, &state.vol, tick_ct, symbol, strategy::FADE_VA_ALERT)
                                {
                                    try_va_fade_signal(&pool, symbol, &alert, state).await;
                                }
                            }
                        }
                    }
                }

                // MON-030 burst alert: every tick feeds the last hour; live
                // ticks are checked once a second.
                {
                    use bilore_core::order_flow::{SignedTick, Tick};
                    let side = state.burst.classifier.classify(tick.price);
                    state.burst.ticks.push_back(SignedTick { tick: Tick { ts: tick.ts, price: tick.price, size: tick.size }, side });
                    while state.burst.ticks.front().is_some_and(|t| t.tick.ts < tick.ts - chrono::Duration::minutes(61)) {
                        state.burst.ticks.pop_front();
                    }
                    let sec = tick.ts.timestamp();
                    if may_signal(tick.ts, state.live_from) && sec != state.burst.last_sec {
                        state.burst.last_sec = sec;
                        let m = bilore_core::tape::metrics(state.burst.ticks.make_contiguous(), tick.ts);
                        let release = state.vol.may_open(tick_ct).err().map(|b| b.to_string());
                        if let Some(alert) = burst_alert::evaluate(&m, release.as_deref()) {
                            if state.burst.throttle.allow(tick.ts) {
                                tracing::info!("{symbol}: burst alert {:+} pt, fade {:?} {} off, {}/{} green", alert.burst, alert.fade, alert.off, alert.greens(), alert.lights.len());
                                notify(&http, &bot_token, &chat_id, &burst_alert::message(symbol, &alert, tick.price)).await;
                            }
                        }
                    }
                }

                // fade-poc-globex (2026-09-30), live ticks only — the startup
                // replay must not open or close Globex sessions.
                if may_signal(tick.ts, state.live_from) {
                    let session = globex::globex_session(tick_ct);
                    if session != state.globex_date {
                        // Globex session ended (08:30) or a new one began
                        // (17:00): close anything still open at the mark.
                        if let Some(mut ot) = state.globex.open.take() {
                            if shadow_trader::close_at_mark(&mut ot.trade, tick.price, state.tick_size, state.tick_value) {
                                let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                                sound::play(sound::AlertKind::Expired);
                                if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, strategy::FADE_POC_GLOBEX, &ot.trade, ot.trust)).await;
                        }
                            }
                        }
                        state.globex = StrategySlot::default();
                        state.globex_date = session;
                        state.globex_prior = match session {
                            Some(d) => fetch_prior_session(&pool, symbol, d, bf.as_deref()).await.unwrap_or(None),
                            None => None,
                        };
                        if let (Some(d), Some(p)) = (session, state.globex_prior) {
                            tracing::info!("{symbol}: Globex session for {d} — fading toward RTH POC {} (VAH {}, VAL {})", p.poc, p.vah, p.val);
                        }
                    }
                    if let (Some(gdate), Some(prior)) = (state.globex_date, state.globex_prior) {
                        let buffer = flip_buffer_ticks * state.tick_size;
                        let dir = fade::fade_direction(tick.price, prior.poc);
                        let held = state.globex.open.as_ref().map(|ot| ot.trade.direction);
                        if held.is_some_and(|h| fade::fade_flipped(h, tick.price, prior.poc, buffer)) {
                            if let Some(ot) = state.globex.invalidate_on_direction_flip(dir) {
                                let why = format!(
                                    "price {} crossed RTH POC {} by more than {flip_buffer_ticks} ticks — fade now {}",
                                    tick.price, prior.poc, dir_upper(dir)
                                );
                                report_invalidated(&pool, symbol, strategy::FADE_POC_GLOBEX, &ot, &why).await;
                            }
                        }
                        // MON-024: retired 2026-10-26 — an open trade still resolves.
                        if strategy::is_active(strategy::FADE_POC_GLOBEX)
                            && state.globex.last_checked_price != Some(tick.price)
                            && gate_allows(&mut state.globex, &state.vol, tick_ct, symbol, strategy::FADE_POC_GLOBEX)
                        {
                            state.globex.last_checked_price = Some(tick.price);
                            try_globex_signal(&pool, symbol, &setup_cfg, tick.price, gdate, prior, state).await;
                        }
                    }

                    // fade-roll-* (2026-10-02), one window each.
                    let buffer = flip_buffer_ticks * state.tick_size;
                    let (tick_size, tick_value) = (state.tick_size, state.tick_value);
                    let vol = &state.vol;
                    for r in state.roll.iter_mut() {
                        let key = (rolling::window_of(tick_ct.time()) == Some(r.cfg.window)).then(|| rolling::session_date(tick_ct));
                        if key != r.key {
                            if let Some(mut ot) = r.slot.open.take() {
                                if shadow_trader::close_at_mark(&mut ot.trade, tick.price, tick_size, tick_value) {
                                    let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                                    sound::play(sound::AlertKind::Expired);
                                    if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, r.cfg.slug, &ot.trade, ot.trust)).await;
                        }
                                }
                            }
                            r.slot = StrategySlot::default();
                            r.key = key;
                        }
                        let (Some(date), Some(snap)) = (r.key, state.rolling.snapshot(r.cfg.periods)) else { continue };
                        let held = r.slot.open.as_ref().map(|ot| ot.trade.direction);
                        if held.is_some_and(|h| fade::fade_flipped(h, tick.price, snap.poc, buffer)) {
                            let dir = fade::fade_direction(tick.price, snap.poc);
                            if let Some(ot) = r.slot.invalidate_on_direction_flip(dir) {
                                let why = format!(
                                    "price {} crossed rolling POC {} by more than {flip_buffer_ticks} ticks — fade now {}",
                                    tick.price, snap.poc, dir_upper(dir)
                                );
                                report_invalidated(&pool, symbol, r.cfg.slug, &ot, &why).await;
                            }
                        }
                        // MON-014: deprecated windows (fade-roll-rth) open nothing.
                        if strategy::is_active(r.cfg.slug)
                            && r.slot.last_checked_price != Some(tick.price)
                            && gate_allows(&mut r.slot, vol, tick_ct, symbol, r.cfg.slug)
                        {
                            r.slot.last_checked_price = Some(tick.price);
                            try_roll_signal(&pool, symbol, &setup_cfg, tick.price, date, &snap, r).await;
                        }
                    }

                    // half-back-rth (MON-028): the 15:00 close, then cancel a
                    // pending setup whose reference changed or whose fill zone
                    // price jumped past, then arm — before the advance below.
                    let day = half_back::in_window(tick_ct.time()).then(|| tick_ct.date());
                    if day != state.hb.day {
                        if let Some(mut ot) = state.hb.slot.open.take() {
                            let mark = state.hb.mark.unwrap_or(tick.price);
                            // like the backtest, a setup that never filled leaves no result
                            let changed = half_back::cancel(&mut ot.trade)
                                || shadow_trader::close_at_mark(&mut ot.trade, mark, tick_size, tick_value);
                            if changed {
                                let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                                tracing::info!("{symbol}: [{}] #{} closed at the RTH end ({mark}, {:?})", strategy::HALF_BACK_RTH, ot.db_id, ot.trade.outcome);
                            }
                        }
                        state.hb = HbSlot { day, ..HbSlot::default() };
                    }
                    if let Some(date) = state.hb.day {
                        state.hb.mark = Some(tick.price);
                        let reference = half_back::reference(&state.rolling);
                        let reference_key = reference.map(|r| r.key);
                        let stale = state.hb.slot.open.as_ref().is_some_and(|ot| {
                            ot.sees(tick.ts) && half_back::cancels(&ot.trade, state.hb.key, reference_key, tick.price)
                        });
                        if stale {
                            if let Some(mut ot) = state.hb.slot.open.take() {
                                half_back::cancel(&mut ot.trade);
                                report_invalidated(&pool, symbol, strategy::HALF_BACK_RTH, &ot, "its reference changed or price jumped past the fill zone").await;
                            }
                        }
                        if state.hb.seen != reference_key {
                            state.hb.seen = reference_key;
                            state.hb.slot.last_checked_price = None; // a new reference re-checks the price
                        }
                        if let Some(r) = reference {
                            if strategy::is_active(strategy::HALF_BACK_RTH)
                                && state.hb.slot.open.is_none()
                                && state.hb.slot.last_checked_price != Some(tick.price)
                                && gate_allows(&mut state.hb.slot, &state.vol, tick_ct, symbol, strategy::HALF_BACK_RTH)
                            {
                                state.hb.slot.last_checked_price = Some(tick.price);
                                try_half_back_signal(&pool, symbol, tick.price, date, &r, &mut state.hb).await;
                            }
                        }
                    }
                }

                // fade-priorpoc-2r (MON-016): flip invalidation against its own
                // prior POC, then the 15:00 close — before the advance below
                // so neither a flipped setup nor a closed trade moves on this tick.
                if priorpoc::in_rth(tick_ct.time()) {
                    state.rth_last = Some(tick.price);
                }
                if let Some(prior) = state.priorpoc_prior {
                    let buffer = flip_buffer_ticks * state.tick_size;
                    let dir = fade::fade_direction(tick.price, prior.poc);
                    let held = state.priorpoc.open.as_ref().filter(|ot| ot.sees(tick.ts)).map(|ot| ot.trade.direction);
                    if held.is_some_and(|h| fade::fade_flipped(h, tick.price, prior.poc, buffer)) {
                        if let Some(ot) = state.priorpoc.invalidate_on_direction_flip(dir) {
                            let why = format!(
                                "price {} crossed prior POC {} by more than {flip_buffer_ticks} ticks — fade now {}",
                                tick.price, prior.poc, dir_upper(dir)
                            );
                            report_invalidated(&pool, symbol, strategy::FADE_PRIORPOC_2R, &ot, &why).await;
                        }
                    }
                }
                if !priorpoc::in_rth(tick_ct.time()) {
                    if let Some(mut ot) = state.priorpoc.open.take_if(|ot| ot.sees(tick.ts)) {
                        let mark = state.rth_last.unwrap_or(tick.price);
                        if priorpoc::close_at_rth_end(&mut ot.trade, mark, state.tick_size, state.tick_value) {
                            let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                            tracing::info!("{symbol}: [{}] #{} closed at the RTH end ({mark})", strategy::FADE_PRIORPOC_2R, ot.db_id);
                        }
                    }
                }

                // MON-017 profile fades: today's sweep state from every RTH
                // tick (the replay rebuilds it after a restart), then flip
                // invalidation against each rule's faded POC and the 15:00 close.
                if priorpoc::in_rth(tick_ct.time()) {
                    if state.pf_trackers.is_empty() {
                        if let Some(p) = &state.pf_prior {
                            let on = db::price_range(&pool, symbol, p.day.and_hms_opt(15, 0, 0).unwrap(), tick_ct.date().and_hms_opt(8, 30, 0).unwrap())
                                .await
                                .unwrap_or(None);
                            let buffer = flip_buffer_ticks * state.tick_size;
                            state.pf_trackers = profile_fade::va_pcts()
                                .into_iter()
                                .map(|pct| (pct, bilore_ml_rs::poc_anchor::TodayTracker::new(pct, on.map(|r| r.0), on.map(|r| r.1), buffer)))
                                .collect();
                            tracing::info!("{symbol}: profile fades tracking RTH {} (prior {}, overnight {:?})", tick_ct.date(), p.day, on);
                        }
                    }
                    for (_, k) in &mut state.pf_trackers {
                        k.on_tick(tick_ct.time(), tick.price, tick.size.max(0) as u64);
                    }
                }
                if let Some(p) = &state.pf_prior {
                    let buffer = flip_buffer_ticks * state.tick_size;
                    for ps in &mut state.pf {
                        let Some((_, k)) = state.pf_trackers.iter().find(|(pct, _)| *pct == ps.cfg.va_pct) else { continue };
                        let Some(prior) = p.at(ps.cfg.va_pct) else { continue };
                        let clear = k.clear(ps.cfg.rule.variant);
                        let poc = profile_fade::faded_poc(&ps.cfg, prior, k.today(), clear);
                        let held = ps.slot.open.as_ref().filter(|ot| ot.sees(tick.ts)).map(|ot| ot.trade.direction);
                        if held.is_some_and(|h| fade::fade_flipped(h, tick.price, poc, buffer)) {
                            if let Some(ot) = ps.slot.invalidate_on_direction_flip(fade::fade_direction(tick.price, poc)) {
                                let why = format!("price {} crossed the faded POC {} by more than {flip_buffer_ticks} ticks", tick.price, poc);
                                report_invalidated(&pool, symbol, ps.cfg.slug, &ot, &why).await;
                            }
                        }
                    }
                }
                if !priorpoc::in_rth(tick_ct.time()) {
                    let mark = state.rth_last.unwrap_or(tick.price);
                    for ps in &mut state.pf {
                        if let Some(mut ot) = ps.slot.open.take_if(|ot| ot.sees(tick.ts)) {
                            if priorpoc::close_at_rth_end(&mut ot.trade, mark, state.tick_size, state.tick_value) {
                                let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                                tracing::info!("{symbol}: [{}] #{} closed at the RTH end ({mark})", ps.cfg.slug, ot.db_id);
                            }
                        }
                    }
                }

                let fixed_slots = [
                    (&mut state.ml, strategy::ML_MODEL),
                    (&mut state.fade, strategy::FADE_POC),
                    (&mut state.fade_fill, strategy::FADE_POC_FILL),
                    (&mut state.globex, strategy::FADE_POC_GLOBEX),
                    (&mut state.wide, strategy::FADE_POC_WIDE),
                    (&mut state.priorpoc, strategy::FADE_PRIORPOC_2R),
                    (&mut state.va_fade, strategy::FADE_VA_ALERT),
                ];
                let roll_slots = state.roll.iter_mut().map(|r| (&mut r.slot, r.cfg.slug));
                let pf_slots = state.pf.iter_mut().map(|p| (&mut p.slot, p.cfg.slug));
                let hb_slot = std::iter::once((&mut state.hb.slot, strategy::HALF_BACK_RTH));
                for (slot, slug) in fixed_slots.into_iter().chain(roll_slots).chain(pf_slots).chain(hb_slot) {
                    // Fills and exits never consult the volatility gate
                    // (SYS-006: blocks stop new setups only).
                    if advance_open_trade(slot, tick.ts, tick.price, state.tick_size, state.tick_value).is_some() {
                        if let Some(ot) = slot.open.as_ref() {
                            // Persist every transition, fills included — a
                            // restart restores open trades from the DB
                            // (restore_open_trade), so an Entered trade must
                            // not read back as still Pending.
                            let _ = db::update_shadow_trade_v2(&pool, ot.db_id, &ot.trade).await;
                            if result_goes_to_telegram(ot.trade.outcome) {
                                sound::play(if ot.trade.outcome == Outcome::Won { sound::AlertKind::Won } else { sound::AlertKind::Lost });
                                if result_goes_to_telegram(ot.trade.outcome) {
                            notify(&http, &bot_token, &chat_id, &telegram::result_message(symbol, slug, &ot.trade, ot.trust)).await;
                        }
                            }
                        }
                    }
                    // Re-arm (2026-09-29): a resolved trade frees the slot
                    // for the strategy's next setup — no one-per-day lock.
                    slot.take_resolved();
                }

                // fade-poc / fade-poc-fill (2026-09-23): checked on every
                // live tick, not just at period boundaries — the fade
                // direction rule (fade::fade_direction) is already a pure
                // function of live price vs. the prior session's static
                // POC, so it doesn't need to wait for a period to close to
                // react. ml-model stays period-boundary-only below (its
                // direction depends on predict()'s period-level features,
                // which would need retraining to react faster — see
                // bilore-project-conf/contracts/strategies.md). Dedup guard
                // avoids redundant evaluation on repeated-price ticks. Two
                // fully independent calls — fade-poc assumes immediate
                // entry, fade-poc-fill waits for an actual fill (see
                // strategy::FADE_POC_FILL's doc comment) — neither's
                // lock/open state affects the other.
                let live = may_signal(tick.ts, state.live_from);
                // MON-014: fade-poc and fade-poc-fill are deprecated (no new
                // setups); fade-poc-wide replaces fade-poc-fill.
                if live
                    && strategy::is_active(strategy::FADE_POC_WIDE)
                    && rth_session_config().period_for(tick.ts).is_some()
                    && state.wide.last_checked_price != Some(tick.price)
                    && gate_allows(&mut state.wide, &state.vol, tick_ct, symbol, strategy::FADE_POC_WIDE)
                {
                    if let Some(prior) = state.prior {
                        state.wide.last_checked_price = Some(tick.price);
                        try_wide_signal(&pool, symbol, &setup_cfg, tick.price, prior, state).await;
                    }
                }
                // MON-016: fade-priorpoc-2r, RTH only, its own 60% prior levels.
                if live
                    && strategy::is_active(strategy::FADE_PRIORPOC_2R)
                    && priorpoc::in_rth(tick_ct.time())
                    && state.priorpoc.last_checked_price != Some(tick.price)
                    && gate_allows(&mut state.priorpoc, &state.vol, tick_ct, symbol, strategy::FADE_PRIORPOC_2R)
                {
                    if let Some(prior) = state.priorpoc_prior {
                        state.priorpoc.last_checked_price = Some(tick.price);
                        try_priorpoc_signal(&pool, symbol, &setup_cfg, tick.price, prior, state).await;
                    }
                }
                // MON-017: each profile fade arms independently.
                if live && priorpoc::in_rth(tick_ct.time()) {
                    if let Some(p) = state.pf_prior.clone() {
                        for i in 0..state.pf.len() {
                            let cfg = state.pf[i].cfg;
                            if !strategy::is_active(cfg.slug)
                                || state.pf[i].slot.last_checked_price == Some(tick.price)
                                || !gate_allows(&mut state.pf[i].slot, &state.vol, tick_ct, symbol, cfg.slug)
                            {
                                continue;
                            }
                            let Some((_, k)) = state.pf_trackers.iter().find(|(pct, _)| *pct == cfg.va_pct) else { continue };
                            let Some(prior) = p.at(cfg.va_pct) else { continue };
                            let (today, clear) = (*k.today(), k.clear(cfg.rule.variant));
                            state.pf[i].slot.last_checked_price = Some(tick.price);
                            try_pf_signal(&pool, symbol, &setup_cfg, tick.price, prior, &today, clear, state.today_ct, &mut state.pf[i]).await;
                        }
                    }
                }
                if live
                    && strategy::is_active(strategy::FADE_POC)
                    && state.prior.is_some()
                    && state.last_completed.is_some()
                    && state.fade.last_checked_price != Some(tick.price)
                    && gate_allows(&mut state.fade, &state.vol, tick_ct, symbol, strategy::FADE_POC)
                {
                    state.fade.last_checked_price = Some(tick.price);
                    try_fade_signal(
                        &pool, nats.as_ref(), symbol,
                        &risk_cfg, &setup_cfg, tick.price, strategy::FADE_POC, true, state,
                    )
                    .await;
                }
                if live
                    && strategy::is_active(strategy::FADE_POC_FILL)
                    && state.prior.is_some()
                    && state.last_completed.is_some()
                    && state.fade_fill.last_checked_price != Some(tick.price)
                    && gate_allows(&mut state.fade_fill, &state.vol, tick_ct, symbol, strategy::FADE_POC_FILL)
                {
                    state.fade_fill.last_checked_price = Some(tick.price);
                    try_fade_signal(
                        &pool, nats.as_ref(), symbol,
                        &risk_cfg, &setup_cfg, tick.price, strategy::FADE_POC_FILL, false, state,
                    )
                    .await;
                }

                if let Some(finished) = state.period_agg.on_tick(tick) {
                    state.cum_up += finished.up_vol as f64;
                    state.cum_dn += finished.down_vol as f64;
                    state.bull_count += u32::from(finished.close > finished.open);
                    state.period_count += 1;
                    state.last_completed = Some(finished);
                    state.swing_bars.push(bilore_core::market_structure::Bar {
                        ts: tick.ts,
                        high: finished.high,
                        low: finished.low,
                        close: finished.close,
                    });

                    // ml-model's direction only changes when a period closes
                    // (its lean is predict()'s period-level read), so its
                    // flip check lives here rather than per tick.
                    if let Some(score) = score_ml(state, &risk_cfg) {
                        if let Some(ot) = state.ml.invalidate_on_direction_flip(score.direction) {
                            let why = format!("ml-model lean flipped to {} (period {})", dir_upper(score.direction), score.next_period_idx);
                            report_invalidated(&pool, symbol, strategy::ML_MODEL, &ot, &why).await;
                        }
                    }

                    if live
                        && strategy::is_active(strategy::ML_MODEL)
                        && state.prior.is_some()
                        && gate_allows(&mut state.ml, &state.vol, tick_ct, symbol, strategy::ML_MODEL)
                    {
                        try_signal(
                            &pool, nats.as_ref(), symbol,
                            &risk_cfg, &setup_cfg, state,
                        )
                        .await;
                    }
                }
            }
        }
    }
}

/// Builds the live feature input for the NEXT period from state accumulated
/// so far today. Shared by both strategies — the fade arm still feeds the
/// trained model's probabilities into `risk_params` for sizing, exactly as
/// the validated `backtest_tick_sim_direction.rs` fade arm did, so it needs
/// the same input.
fn build_live_input(
    state: &PerSymbolState,
    prior_levels: &ProfileLevels,
    ib_high: Option<Decimal>,
    ib_low: Option<Decimal>,
    prev: &PeriodBar,
) -> LivePeriodInput {
    let prev_tot = (prev.up_vol + prev.down_vol) as f64;
    let prev_delta_ratio = if prev_tot > 0.0 { (prev.up_vol - prev.down_vol) as f64 / prev_tot } else { 0.0 };
    let cum_tot = state.cum_up + state.cum_dn;
    let cum_delta_ratio = if cum_tot > 0.0 { (state.cum_up - state.cum_dn) / cum_tot } else { 0.0 };
    let bull_frac = if state.period_count > 0 { state.bull_count as f64 / state.period_count as f64 } else { 0.0 };

    let (swing_highs, swing_lows) =
        bilore_core::market_structure::find_pivots(&state.swing_bars, bilore_ml_rs::features::SWING_PIVOT_N);
    LivePeriodInput {
        period_idx: prev.period_idx + 1,
        open: prev.close, // best available "current price" — the new period's own open isn't known until it prints a tick
        ib_high,
        ib_low,
        ref_poc: prior_levels.poc,
        ref_vah: prior_levels.vah,
        ref_val: prior_levels.val,
        ref_high: state.prior_hilo.map(|(h, _)| h).unwrap_or(Decimal::ZERO),
        ref_low: state.prior_hilo.map(|(_, l)| l).unwrap_or(Decimal::ZERO),
        prev_bullish: prev.close > prev.open,
        prev_range: prev.high - prev.low,
        prev_volume: prev.volume,
        bull_frac,
        prev_delta_ratio,
        cum_delta_ratio,
        nearest_rally_high: swing_highs.last().map(|p| p.price),
        nearest_pullback_low: swing_lows.last().map(|p| p.price),
    }
}

/// ml-model's read for the NEXT period: probabilities, both sides'
/// risk_params, and the lean (higher-confidence side, Long on a tie).
/// Shared by `try_signal` and the period-close direction-flip check so the
/// two can never disagree about which way ml-model leans. `None` past the
/// 13-period RTH cap, before a prior session / completed period / any
/// trade today exists.
struct MlScore {
    next_period_idx: usize,
    prev: PeriodBar,
    prior_levels: ProfileLevels,
    probs: Probabilities,
    r_long: RiskParams,
    r_short: RiskParams,
    direction: Direction,
}

fn score_ml(state: &PerSymbolState, risk_cfg: &RiskConfig) -> Option<MlScore> {
    let prev = state.last_completed?;
    let next_period_idx = prev.period_idx + 1;
    if next_period_idx > 12 {
        return None; // past the 13-period RTH cap (A-M)
    }
    let prior_levels = state.prior?;
    // no trades recorded yet today — nothing to score against
    let metrics = state.tpo.metrics_for_date(state.today_ct)?;

    let input = build_live_input(state, &prior_levels, metrics.ib_high, metrics.ib_low, &prev);
    let probs: Probabilities = predict(&state.trained.models, &state.trained.means, &state.trained.stds, &input);

    let tick_value_f64 = state.tick_value.to_f64().unwrap_or(1.25);
    let r_long = risk_params(Direction::Long, &probs, 1, &state.trained.quality, risk_cfg, tick_value_f64);
    let r_short = risk_params(Direction::Short, &probs, 1, &state.trained.quality, risk_cfg, tick_value_f64);
    let direction = if r_long.confidence >= r_short.confidence { Direction::Long } else { Direction::Short };
    Some(MlScore { next_period_idx, prev, prior_levels, probs, r_long, r_short, direction })
}

/// `FADE_FLIP_BUFFER_TICKS` — how many ticks past the prior POC price must
/// go before a pending fade setup counts as flipped (`fade::fade_flipped`).
/// Default 4 (1 point on MES/MNQ); unparseable or negative → default.
fn flip_buffer_ticks(env: Option<&str>) -> Decimal {
    env.and_then(|v| v.trim().parse::<Decimal>().ok()).filter(|t| !t.is_sign_negative()).unwrap_or(Decimal::from(4))
}

fn dir_upper(d: Direction) -> &'static str {
    match d {
        Direction::Long => "LONG",
        Direction::Short => "SHORT",
    }
}

/// End-of-day Telegram summary (`bilore_monitor::daily_summary`): today's
/// trades per strategy + the cumulative go-live gate. A DB error skips
/// today's summary (logged) rather than sending a wrong one.
async fn send_daily_summary(
    pool: &PgPool,
    http: &reqwest::Client,
    bot_token: &str,
    chat_id: &str,
    day: NaiveDate,
    roots: &[&str],
) {
    const STRATEGIES: [&str; SUMMARY_STRATEGIES.len()] = SUMMARY_STRATEGIES;
    let week = db::fetch_summary_rows(pool, daily_summary::week_start(day), day, roots).await;
    let resolved = db::fetch_resolved_gate_rows(pool, roots).await;
    let (week, resolved) = match (week, resolved) {
        (Ok(w), Ok(r)) => (w, r),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!("daily summary for {day} skipped — DB read failed: {e}");
            return;
        }
    };
    let gates = gate::compute_gates(&gate::group_by_strategy(&resolved), &STRATEGIES, &gate::TRUST_CFG);
    let mut msg = daily_summary::summary_message(day, &roots.join("+"), &STRATEGIES, &week, &gates, &gate::TRUST_CFG);
    // MON-026: shadow vs paper/live, when anything was executed. A read
    // error drops only this section.
    match db::fetch_exec_pairs(pool).await {
        Ok(pairs) => {
            if let Some(section) = bilore_monitor::exec_compare::section(&pairs, day) {
                msg.push_str(&section);
            }
        }
        Err(e) => tracing::warn!("daily summary for {day}: shadow vs paper/live section skipped — {e}"),
    }
    // MON-029: pause limits against the backtest's worst case. A read error
    // drops only this section, and says so.
    match pause_statuses(pool).await {
        Ok(statuses) => {
            if let Some(section) = bilore_monitor::pause_limits::section(&statuses) {
                msg.push_str(&section);
            }
        }
        Err(e) => {
            tracing::warn!("daily summary for {day}: pause limits skipped — {e}");
            msg.push_str(&format!("\n<b>Pause limits</b>: not checked — {e}\n"));
        }
    }
    notify(http, bot_token, chat_id, &msg).await;
}

/// Arm a `fade-poc-wide` setup at `price` (MON-014, `bilore_monitor::wide`):
/// a Pending trade (fill required) stored under today's date.
async fn try_wide_signal(
    pool: &PgPool,
    symbol: &str,
    setup_cfg: &TradeSetupConfig,
    price: Decimal,
    prior: ProfileLevels,
    state: &mut PerSymbolState,
) {
    let setup = match wide::wide_setup(price, &prior, &state.wide.stopped, setup_cfg) {
        Ok(s) => s,
        Err(reason) => {
            if state.wide.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {} setup: {reason}", strategy::FADE_POC_WIDE);
                state.wide.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    let trade = ShadowTrade::new(setup.direction, setup.entry, setup.entry, setup.stop, Some(setup.target), 1, true);
    match db::insert_shadow_trade_v2(pool, state.today_ct, symbol, strategy::FADE_POC_WIDE, None, &trade).await {
        Ok(id) => state.wide.open = Some(OpenTrade { db_id: id, trade, trust: 0.0, since: Utc::now() }),
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", strategy::FADE_POC_WIDE);
            return;
        }
    }
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!(
        "{symbol} LOCKED [{}]: {:?} entry={} stop={} (80 ticks) target={} (2R) (prior RTH POC={}, anchor {})",
        strategy::FADE_POC_WIDE, setup.direction, setup.entry, setup.stop, setup.target, prior.poc, setup.anchor
    );
}

/// MON-021: the NATS client order intents go out on (set at startup).
static EXEC_NATS: std::sync::OnceLock<async_nats::Client> = std::sync::OnceLock::new();

/// MON-029: each `[pause_limits.<slug>]` strategy checked against its record.
async fn pause_statuses(pool: &PgPool) -> std::result::Result<Vec<bilore_monitor::pause_limits::Status>, String> {
    let text = std::fs::read_to_string(trading_rules_path()).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for (slug, limit) in bilore_monitor::pause_limits::read_limits(&text)? {
        let record = db::fetch_pause_record(pool, &slug).await.map_err(|e| e.to_string())?;
        out.push(bilore_monitor::pause_limits::status(&slug, &record, limit));
    }
    Ok(out)
}

fn trading_rules_path() -> std::path::PathBuf {
    std::env::var("BILORE_TRADING_RULES").map(Into::into).unwrap_or_else(|_| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../bilore-ml/config/trading_rules.toml")
    })
}

/// MON-021 (SYS-009-R1): after a shadow trade is recorded, publish it as an
/// order intent if `[execution]` lists the strategy and bilore-core's gate
/// allows it, on its own mode's subject (MON-023, SYS-014). The config and the kill switch are re-read every time. The
/// volatility block is always clear here: a setup is only created after
/// `gate_allows` passed on this same tick.
async fn maybe_execute(pool: &PgPool, symbol: &str, slug: &str, trade_id: i64, trade: &ShadowTrade) {
    use bilore_core::execution::{intent_subject, may_execute, ExecMode, OrderIntent};
    let settings = match std::fs::read_to_string(trading_rules_path()).map_err(|e| e.to_string()).and_then(|t| exec::read_config(&t)) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("{symbol}: [{slug}] #{trade_id} not executed — trading rules unreadable: {e}");
            return;
        }
    };
    // SYS-014: each strategy has its own mode; caps and realized P&L are that mode's account.
    let listed = settings.exec.mode_for(slug);
    if listed == ExecMode::Off {
        return;
    }
    let mode_name = if listed == ExecMode::Live { "live" } else { "paper" };
    let today = Utc::now().with_timezone(&Chicago).date_naive();
    let realized = match db::realized_today(pool, mode_name, today).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("{symbol}: [{slug}] #{trade_id} not executed — live_orders unreadable: {e}");
            return;
        }
    };
    let gate_passed = listed == ExecMode::Live
        && match db::fetch_resolved_gate_rows(pool, &["MES"]).await {
            Ok(rows) => {
                let gates = gate::compute_gates(&gate::group_by_strategy(&rows), &[slug], &gate::TRUST_CFG);
                gates.get(slug).is_some_and(|m| m.meets_threshold)
            }
            Err(_) => false,
        };
    let kill = exec::kill_switch_path().exists();
    // SYS-001-R2: the caps live in strategy_caps, re-read every time like the config.
    let saved = match db::saved_caps(pool).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("{symbol}: [{slug}] #{trade_id} not executed — strategy_caps unreadable: {e}");
            return;
        }
    };
    // SYS-016: the mode's open orders, for its max-open cap.
    let open_orders = match db::open_orders(pool, mode_name).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!("{symbol}: [{slug}] #{trade_id} not executed — open orders unreadable: {e}");
            return;
        }
    };
    let mut book = exec::book_from(&saved);
    let checks = exec::checks(&settings, slug, symbol, &realized, &mut book, today, gate_passed, false, kill);
    let checks = bilore_core::execution::Checks { open_orders, ..checks };
    if let Some(capped_on) = exec::newly_capped(&saved, &book, slug) {
        if let Err(e) = db::save_cap(pool, slug, capped_on).await {
            tracing::error!("{symbol}: [{slug}] cap not saved: {e}");
        }
        let (token, chat) = (std::env::var("TELEGRAM_BOT_TOKEN").unwrap_or_default(), std::env::var("TELEGRAM_CHAT_ID").unwrap_or_default());
        let text = format!("🛑 <b>[V2][{slug}] STOPPED — daily loss cap</b> ({mode_name})\nShadow-only for the rest of today; back by itself on the next trading day (or now: <code>bilore enable {slug}</code>)");
        notify(&reqwest::Client::new(), &token, &chat, &text).await;
    }
    let mode = match may_execute(&settings.exec, slug, &checks) {
        Ok(m) => m,
        Err(blocked) => {
            tracing::info!("{symbol}: [{slug}] #{trade_id} stays shadow-only ({mode_name}): {blocked:?}");
            return;
        }
    };
    let intent = OrderIntent::new_order(mode, trade_id, slug, symbol, trade);
    let Some(nc) = EXEC_NATS.get() else {
        tracing::error!("{symbol}: [{slug}] #{trade_id} intent not sent — no NATS connection");
        return;
    };
    let js = async_nats::jetstream::new(nc.clone());
    let stream = async_nats::jetstream::stream::Config {
        name: "BILORE_ORDERS".to_string(),
        subjects: vec!["bilore.order.>".to_string()],
        ..Default::default()
    };
    if let Err(e) = js.get_or_create_stream(stream).await {
        tracing::error!("{symbol}: [{slug}] #{trade_id} intent not sent — JetStream stream: {e}");
        return;
    }
    let payload = serde_json::to_vec(&intent).unwrap_or_default();
    match js.publish(intent_subject(mode), payload.into()).await {
        Ok(ack) => match ack.await {
            Ok(_) => tracing::info!(
                "{symbol} INTENT [{slug}] #{trade_id} {mode_name}: {} entry={} stop={} target={:?}",
                intent.direction, intent.entry, intent.stop, intent.target
            ),
            Err(e) => tracing::error!("{symbol}: [{slug}] #{trade_id} intent not acknowledged: {e}"),
        },
        Err(e) => tracing::error!("{symbol}: [{slug}] #{trade_id} intent publish failed: {e}"),
    }
}

/// MON-025: record the value-area alert as a `fade-va-alert` trade, entered
/// at the alert price (`va_alert::Alert::shadow_trade`), dated by its
/// session's trading date.
async fn try_va_fade_signal(pool: &PgPool, symbol: &str, alert: &va_alert::Alert, state: &mut PerSymbolState) {
    let trade = alert.shadow_trade(state.tick_size, state.tick_value);
    let trust = alert.trust();
    let date = va_alert::trading_date(&alert.session);
    match db::insert_shadow_trade_v2(pool, date, symbol, strategy::FADE_VA_ALERT, Some(trust), &trade).await {
        Ok(id) => {
            // Entered at once: write the entry price and time.
            let _ = db::update_shadow_trade_v2(pool, id, &trade).await;
            state.va_fade.open = Some(OpenTrade { db_id: id, trade, trust, since: Utc::now() });
            state.va_fade_session = Some(alert.session);
            state.va_fade_mark = Some(alert.price);
            maybe_execute(pool, symbol, strategy::FADE_VA_ALERT, id, &trade).await;
            tracing::info!(
                "{symbol} LOCKED [{}]: {:?} entry={} stop={} (8 pt) target={} (POC) trust {:.0}%",
                strategy::FADE_VA_ALERT, trade.direction, alert.price, trade.stop, alert.poc, trust * 100.0
            );
        }
        Err(e) => tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", strategy::FADE_VA_ALERT),
    }
}

/// Arm a `fade-priorpoc-2r` setup at `price` (MON-016, `bilore_monitor::priorpoc`):
/// a Pending trade (fill required) stored under today's date.
async fn try_priorpoc_signal(
    pool: &PgPool,
    symbol: &str,
    setup_cfg: &TradeSetupConfig,
    price: Decimal,
    prior: ProfileLevels,
    state: &mut PerSymbolState,
) {
    let setup = match priorpoc::setup(price, &prior, &state.priorpoc.stopped, setup_cfg) {
        Ok(s) => s,
        Err(reason) => {
            if state.priorpoc.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {} setup: {reason}", strategy::FADE_PRIORPOC_2R);
                state.priorpoc.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    let trade = ShadowTrade::new(setup.direction, setup.entry, setup.entry, setup.stop, Some(setup.target), 1, true);
    let trust = priorpoc::trust(price, &prior, &setup);
    match db::insert_shadow_trade_v2(pool, state.today_ct, symbol, strategy::FADE_PRIORPOC_2R, Some(trust), &trade).await {
        Ok(id) => {
            state.priorpoc.open = Some(OpenTrade { db_id: id, trade, trust, since: Utc::now() });
            maybe_execute(pool, symbol, strategy::FADE_PRIORPOC_2R, id, &trade).await;
        }
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", strategy::FADE_PRIORPOC_2R);
            return;
        }
    }
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!(
        "{symbol} LOCKED [{}]: {:?} entry={} stop={} (40 ticks) target={} (2R) (prior RTH POC={}, 60% VA {}-{}, anchor {}, trust {:.0}%)",
        strategy::FADE_PRIORPOC_2R, setup.direction, setup.entry, setup.stop, setup.target, prior.poc, prior.val, prior.vah, setup.anchor, trust * 100.0
    );
}

/// Arm a MON-017 profile-fade setup at `price` (`bilore_monitor::profile_fade`):
/// a Pending trade (fill required) stored under today's date.
#[allow(clippy::too_many_arguments)]
async fn try_pf_signal(
    pool: &PgPool,
    symbol: &str,
    setup_cfg: &TradeSetupConfig,
    price: Decimal,
    prior: bilore_ml_rs::poc_anchor::Profile3,
    today: &bilore_ml_rs::poc_anchor::Today,
    clear: bool,
    session_date: NaiveDate,
    ps: &mut PfSlot,
) {
    let slug = ps.cfg.slug;
    let armed = match profile_fade::setup(&ps.cfg, prior, today, clear, price, &ps.slot.stopped, setup_cfg) {
        Ok(a) => a,
        Err(reason) => {
            if ps.slot.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {slug} setup: {reason}");
                ps.slot.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    let trust = profile_fade::trust(&ps.cfg, price, today, &armed);
    let trade = armed.trade;
    match db::insert_shadow_trade_v2(pool, session_date, symbol, slug, Some(trust), &trade).await {
        Ok(id) => {
            ps.slot.open = Some(OpenTrade { db_id: id, trade, trust, since: Utc::now() });
            maybe_execute(pool, symbol, slug, id, &trade).await;
        }
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({slug}) failed, setup not tracked: {e}");
            return;
        }
    }
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!(
        "{symbol} LOCKED [{slug}]: {:?} entry={} stop={} target={:?} (faded POC={}, {}clear, anchor {}, trust {:.0}%)",
        trade.direction, trade.entry_lo, trade.stop, trade.target_1, armed.faded_poc, if clear { "" } else { "not " }, armed.anchor, trust * 100.0
    );
}

/// Arm a `fade-poc-globex` setup at `price` (see `bilore_monitor::globex`):
/// a Pending trade (fill required) stored under the Globex session's
/// trading date, with a SETUP alert. Untracked setups are never alerted.
#[allow(clippy::too_many_arguments)]
async fn try_globex_signal(
    pool: &PgPool,
    symbol: &str,
    setup_cfg: &TradeSetupConfig,
    price: Decimal,
    session_date: NaiveDate,
    prior: ProfileLevels,
    state: &mut PerSymbolState,
) {
    let setup = match globex::globex_setup(price, &prior, &state.globex.stopped, setup_cfg) {
        Ok(s) => s,
        Err(reason) => {
            if state.globex.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {} setup: {reason}", strategy::FADE_POC_GLOBEX);
                state.globex.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    let trade = ShadowTrade::new(setup.direction, setup.entry, setup.entry, setup.stop, Some(setup.target), 1, true);
    match db::insert_shadow_trade_v2(pool, session_date, symbol, strategy::FADE_POC_GLOBEX, None, &trade).await {
        Ok(id) => {
            state.globex.open = Some(OpenTrade { db_id: id, trade, trust: 0.0, since: Utc::now() });
            maybe_execute(pool, symbol, strategy::FADE_POC_GLOBEX, id, &trade).await;
        }
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", strategy::FADE_POC_GLOBEX);
            return;
        }
    }
    tracing::info!(
        "{symbol} LOCKED [{}]: {:?} entry={} stop={} target={} (RTH POC={}, anchor {})",
        strategy::FADE_POC_GLOBEX, setup.direction, setup.entry, setup.stop, setup.target, prior.poc, setup.anchor
    );
    sound::play(sound::AlertKind::Setup);
    let msg = format!(
        "🌙 <b>[V2][{}] SETUP — {symbol}</b>\nDirection : <b>{:?}</b>\nEntry     : <b>{:.2}</b> (waits for a fill)\nStop      : {:.2} (60 ticks)\nTarget    : {:.2} (2R)\nRTH POC   : {:.2} · anchor {}",
        strategy::FADE_POC_GLOBEX, setup.direction, setup.entry, setup.stop, setup.target, prior.poc, setup.anchor
    );
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!("{}", msg.replace("<b>", "").replace("</b>", ""));
}

/// Arm a `fade-roll-*` setup at `price` from the rolling levels (see
/// `bilore_monitor::rolling`): a Pending trade stored under the window's
/// session date, with a SETUP alert. Untracked setups are never alerted.
#[allow(clippy::too_many_arguments)]
async fn try_roll_signal(
    pool: &PgPool,
    symbol: &str,
    setup_cfg: &TradeSetupConfig,
    price: Decimal,
    session_date: NaiveDate,
    snap: &rolling::Snapshot,
    r: &mut RollSlot,
) {
    let setup = match rolling::roll_setup(price, snap, &r.slot.stopped, r.cfg.geometry, setup_cfg) {
        Ok(s) => s,
        Err(reason) => {
            if r.slot.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {} setup: {reason}", r.cfg.slug);
                r.slot.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    let trade = ShadowTrade::new(setup.direction, setup.entry, setup.entry, setup.stop, Some(setup.target), 1, true);
    match db::insert_shadow_trade_v2(pool, session_date, symbol, r.cfg.slug, None, &trade).await {
        Ok(id) => {
            r.slot.open = Some(OpenTrade { db_id: id, trade, trust: 0.0, since: Utc::now() });
            maybe_execute(pool, symbol, r.cfg.slug, id, &trade).await;
        }
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", r.cfg.slug);
            return;
        }
    }
    tracing::info!(
        "{symbol} LOCKED [{}]: {:?} entry={} stop={} target={} (rolling POC={} over {} periods, anchor {})",
        r.cfg.slug, setup.direction, setup.entry, setup.stop, setup.target, snap.poc, r.cfg.periods, setup.anchor
    );
    sound::play(sound::AlertKind::Setup);
    let msg = format!(
        "🔁 <b>[V2][{}] SETUP — {symbol}</b>\nDirection : <b>{:?}</b>\nEntry     : <b>{:.2}</b> (waits for a fill)\nStop      : {:.2}\nTarget    : {:.2}\nRolling   : POC {:.2} · VAH {:.2} · VAL {:.2} ({} periods) · anchor {}",
        r.cfg.slug, setup.direction, setup.entry, setup.stop, setup.target, snap.poc, snap.vah, snap.val, r.cfg.periods, setup.anchor
    );
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!("{}", msg.replace("<b>", "").replace("</b>", ""));
}

/// Arm a half-back-rth setup (MON-028) at `price` on reference `r`: a
/// Pending stop-type trade stored under today's date. Shadow only — never
/// published to the order executor (its limit entries would fill a
/// stop-type entry at once).
async fn try_half_back_signal(pool: &PgPool, symbol: &str, price: Decimal, date: NaiveDate, r: &RefRange, hb: &mut HbSlot) {
    let (trade, plan) = match half_back::setup(price, r, &hb.used) {
        Ok(x) => x,
        Err(reason) => {
            if hb.slot.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {} setup: {reason}", strategy::HALF_BACK_RTH);
                hb.slot.last_logged_reason = Some(reason);
            }
            return;
        }
    };
    match db::insert_shadow_trade_v2(pool, date, symbol, strategy::HALF_BACK_RTH, None, &trade).await {
        Ok(id) => {
            hb.used.push((r.key, trade.direction));
            hb.key = Some(r.key);
            hb.slot.open = Some(OpenTrade { db_id: id, trade, trust: 0.0, since: Utc::now() });
        }
        Err(e) => {
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({}) failed, setup not tracked: {e}", strategy::HALF_BACK_RTH);
            return;
        }
    }
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!(
        "{symbol} LOCKED [{}]: {:?} entry={} stop={} target={} (half-back {} of the last {} periods {}-{})",
        strategy::HALF_BACK_RTH, plan.direction, plan.entry, plan.stop, plan.target,
        bilore_ml_rs::half_back::half_back(r), half_back::PERIODS, r.low, r.high
    );
    sound::play(sound::AlertKind::Setup);
}

/// Persist + alert a pending setup cancelled by
/// `StrategySlot::invalidate_on_direction_flip`. The cockpit needs nothing
/// extra: the re-armed strategy publishes a fresh `LiveModelState` on its
/// next evaluation, replacing the stale locked one.
#[allow(clippy::too_many_arguments)]
async fn report_invalidated(
    pool: &PgPool,
    symbol: &str,
    strategy_label: &str,
    ot: &OpenTrade,
    why: &str,
) {
    tracing::info!("{symbol} INVALIDATED [{strategy_label}] pending {:?} @ {}: {why}", ot.trade.direction, ot.trade.entry_lo);
    if let Err(e) = db::update_shadow_trade_v2(pool, ot.db_id, &ot.trade).await {
        tracing::error!("{symbol}: update_shadow_trade_v2 (invalidated) failed: {e}");
    }
    if let Err(e) = db::set_shadow_trade_v2_notes(pool, ot.db_id, why).await {
        tracing::error!("{symbol}: set_shadow_trade_v2_notes failed: {e}");
    }
    sound::play(sound::AlertKind::Expired);
    // MON-012: logged, not sent to Telegram.
    tracing::info!("{symbol}: [{strategy_label}] INVALIDATED — {why}");
}

#[allow(clippy::too_many_arguments)]
async fn try_signal(
    pool: &PgPool,
    nats: Option<&async_nats::Client>,
    symbol: &str,
    risk_cfg: &RiskConfig,
    setup_cfg: &TradeSetupConfig,
    state: &mut PerSymbolState,
) {
    let Some(MlScore { next_period_idx, prev, prior_levels, probs, r_long, r_short, direction }) = score_ml(state, risk_cfg)
    else {
        return;
    };
    tracing::debug!(
        "{symbol} period {next_period_idx} probs: bullish={:.3} break_vah={:.3} break_val={:.3} return_poc={:.3}",
        probs.p_bullish, probs.p_break_vah, probs.p_break_val, probs.p_return_poc
    );
    let lean_risk = if direction == Direction::Long { r_long.clone() } else { r_short.clone() };

    let result = match trade_setup(direction, prev.close, &prior_levels, &lean_risk, None, setup_cfg) {
        SetupResult::Setup(s) if state.ml.is_blocked(direction, s.entry_price) => {
            SetupResult::NoSetup(format!("{direction:?} at {} was stopped out earlier today", s.entry_price))
        }
        r => r,
    };

    // Publish the live MODEL/RISK/TRADE SETUP read regardless of outcome —
    // bilore-cockpit displays exactly this, whether or not it locks, same
    // scope as the debug log above. See bilore_ml_rs::live_state's own
    // doc comment for why this is a flat DTO, not the internal types.
    if let Some(nc) = nats {
        let state_msg = LiveModelState {
            symbol: symbol.to_string(),
            period_idx: next_period_idx,
            ts: Utc::now(),
            p_bullish: probs.p_bullish,
            p_break_vah: probs.p_break_vah,
            p_break_val: probs.p_break_val,
            p_return_poc: probs.p_return_poc,
            long_confidence: r_long.confidence,
            long_tier: r_long.tier_label.clone(),
            long_action: format!("{:?}", r_long.action),
            long_allowed: r_long.allowed,
            long_max_loss_ticks: r_long.max_loss_ticks,
            long_max_loss_dollars: r_long.max_loss_dollars,
            short_confidence: r_short.confidence,
            short_tier: r_short.tier_label.clone(),
            short_action: format!("{:?}", r_short.action),
            short_allowed: r_short.allowed,
            short_max_loss_ticks: r_short.max_loss_ticks,
            short_max_loss_dollars: r_short.max_loss_dollars,
            lean: format!("{direction:?}"),
            strategy: strategy::ML_MODEL.to_string(),
            // Entry trust only exists alongside an actual setup (contracts/
            // strategies.md, "Trust metric"): ml-model's is the leaned
            // side's risk_params confidence.
            entry_trust: match &result {
                SetupResult::Setup(_) => Some(lean_risk.confidence),
                SetupResult::NoSetup(_) => None,
            },
            setup: match &result {
                SetupResult::Setup(s) => Some(LiveSetup {
                    direction: format!("{:?}", s.direction),
                    entry: s.entry_price.to_f64().unwrap_or(0.0),
                    stop: s.stop.to_f64().unwrap_or(0.0),
                    target: s.targets[0].price.to_f64().unwrap_or(0.0),
                }),
                SetupResult::NoSetup(_) => None,
            },
            locked: false, // set true below if this one actually gets locked
            reason: match &result {
                SetupResult::NoSetup(reason) => Some(reason.clone()),
                SetupResult::Setup(_) => None,
            },
        };
        if let Ok(payload) = serde_json::to_vec(&state_msg) {
            let _ = nc.publish(bilore_ml_rs::live_state::subject(symbol), payload.into()).await;
        }
    }

    let setup = match result {
        SetupResult::Setup(s) => s,
        SetupResult::NoSetup(reason) => {
            tracing::debug!("{symbol}: no ml-model setup for period {next_period_idx}: {reason}");
            return;
        }
    };

    tracing::info!(
        "{symbol} LOCKED [ml-model]: {:?} entry={} stop={} target={} confidence={:.2} tier={}",
        setup.direction, setup.entry_price, setup.stop, setup.targets[0].price, lean_risk.confidence, lean_risk.tier_label
    );

    let mut trade = ShadowTrade::new(direction, setup.entry_price, setup.entry_price, setup.stop, Some(setup.targets[0].price), 1, true);
    trade.outcome = Outcome::Entered;
    trade.entry_price = Some(setup.entry_price);

    match db::insert_shadow_trade_v2(pool, state.today_ct, symbol, strategy::ML_MODEL, Some(lean_risk.confidence), &trade).await {
        Ok(id) => state.ml.open = Some(OpenTrade { db_id: id, trade, trust: lean_risk.confidence, since: Utc::now() }),
        Err(e) => {
            // No alert for a trade that isn't tracked — and with no daily
            // lock, alerting anyway would re-send it on every evaluation.
            tracing::error!("{symbol}: insert_shadow_trade_v2 failed, setup not tracked: {e}");
            return;
        }
    }

    if let Some(nc) = nats {
        let state_msg = LiveModelState {
            symbol: symbol.to_string(),
            period_idx: next_period_idx,
            ts: Utc::now(),
            p_bullish: probs.p_bullish,
            p_break_vah: probs.p_break_vah,
            p_break_val: probs.p_break_val,
            p_return_poc: probs.p_return_poc,
            long_confidence: r_long.confidence,
            long_tier: r_long.tier_label.clone(),
            long_action: format!("{:?}", r_long.action),
            long_allowed: r_long.allowed,
            long_max_loss_ticks: r_long.max_loss_ticks,
            long_max_loss_dollars: r_long.max_loss_dollars,
            short_confidence: r_short.confidence,
            short_tier: r_short.tier_label.clone(),
            short_action: format!("{:?}", r_short.action),
            short_allowed: r_short.allowed,
            short_max_loss_ticks: r_short.max_loss_ticks,
            short_max_loss_dollars: r_short.max_loss_dollars,
            lean: format!("{direction:?}"),
            strategy: strategy::ML_MODEL.to_string(),
            entry_trust: Some(lean_risk.confidence),
            setup: Some(LiveSetup {
                direction: format!("{:?}", setup.direction),
                entry: setup.entry_price.to_f64().unwrap_or(0.0),
                stop: setup.stop.to_f64().unwrap_or(0.0),
                target: setup.targets[0].price.to_f64().unwrap_or(0.0),
            }),
            locked: true,
            reason: None,
        };
        if let Ok(payload) = serde_json::to_vec(&state_msg) {
            let _ = nc.publish(bilore_ml_rs::live_state::subject(symbol), payload.into()).await;
        }
    }

    sound::play(sound::AlertKind::Setup);
    let msg = format!(
        "🟢 <b>[V2][ml-model] SETUP — {symbol}</b>\nDirection : <b>{:?}</b>\nEntry     : <b>{:.2}</b>\nStop      : {:.2}\nTarget    : {:.2}\nTrust     : {:.0}% ({})",
        setup.direction, setup.entry_price, setup.stop, setup.targets[0].price, lean_risk.confidence * 100.0, lean_risk.tier_label
    );
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!("{}", msg.replace("<b>", "").replace("</b>", ""));
}

/// `fade-poc` strategy (2026-09-18) — same machinery as `try_signal`, with
/// direction overridden by the fade-toward-POC rule (`bilore_monitor::fade`,
/// `bilore-project-conf/contracts/strategies.md`). Mirrors the validated
/// `backtest_tick_sim_direction.rs` fade arm: the trained model's
/// probabilities still feed `risk_params` sizing — only direction selection
/// differs. Tracks its own shadow trade in the `state.fade` slot, fully
/// independent of the `ml-model` slot.
///
/// **Live-tick triggering (2026-09-23):** called on every live tick now
/// (see the call site in the tick loop), not just at period boundaries —
/// `live_price` is the actual current tick price, used as both the fade
/// rule's direction input and the `trade_setup` entry anchor. `predict()`/
/// `risk_params` still score against `prev` (`state.last_completed`, the
/// last *completed* period) exactly as before — only the entry side moved
/// to live price, deliberately leaving `ml-model`'s period cadence
/// untouched for a clean A/B. This is a new, not-yet-independently-
/// backtested variant of the rule — see
/// `bilore-project-conf/contracts/strategies.md`'s "Known deviations"
/// section.
///
/// **Two strategies, one function (2026-09-23):** `strategy_label`
/// selects which of `state.fade`/`state.fade_fill` this call tracks
/// (`strategy::FADE_POC` / `strategy::FADE_POC_FILL`), and
/// `assume_immediate_fill` controls the one behavioral difference between
/// them — `fade-poc` counts a setup as entered the instant it's found;
/// `fade-poc-fill` leaves the trade `Pending` and lets the existing
/// per-tick `shadow_trader::on_price` loop enter it only on a real zone
/// touch (already-built, already-tested logic in
/// `bilore_core::shadow_trader` — nothing new there, just no longer
/// skipped for this variant). See model-analysis.md §6.11 for why both
/// are worth tracking rather than picking one.
#[allow(clippy::too_many_arguments)]
async fn try_fade_signal(
    pool: &PgPool,
    nats: Option<&async_nats::Client>,
    symbol: &str,
    risk_cfg: &RiskConfig,
    setup_cfg: &TradeSetupConfig,
    live_price: Decimal,
    strategy_label: &str,
    assume_immediate_fill: bool,
    state: &mut PerSymbolState,
) {
    let Some(prev) = state.last_completed else { return };
    let next_period_idx = prev.period_idx + 1;
    if next_period_idx > 12 {
        return; // past the 13-period RTH cap (A-M)
    }

    let Some(prior_levels) = state.prior else { return };

    let metrics = state.tpo.metrics_for_date(state.today_ct);
    let (ib_high, ib_low) = match &metrics {
        Some(m) => (m.ib_high, m.ib_low),
        None => return, // no trades recorded yet today — nothing to score against
    };

    let input = build_live_input(state, &prior_levels, ib_high, ib_low, &prev);
    let probs: Probabilities = predict(&state.trained.models, &state.trained.means, &state.trained.stds, &input);
    let tick_value_f64 = state.tick_value.to_f64().unwrap_or(1.25);
    let r_long = risk_params(Direction::Long, &probs, 1, &state.trained.quality, risk_cfg, tick_value_f64);
    let r_short = risk_params(Direction::Short, &probs, 1, &state.trained.quality, risk_cfg, tick_value_f64);

    // The one difference from try_signal: direction comes from the fade
    // rule (live price vs prior POC), not from which side has higher
    // confidence.
    let direction = fade::fade_direction(live_price, prior_levels.poc);
    let lean_risk = if direction == Direction::Long { r_long.clone() } else { r_short.clone() };

    let blocked_by = if assume_immediate_fill { &state.fade } else { &state.fade_fill };
    let result = match trade_setup(direction, live_price, &prior_levels, &lean_risk, None, setup_cfg) {
        SetupResult::Setup(s) if blocked_by.is_blocked(direction, s.entry_price) => {
            SetupResult::NoSetup(format!("{direction:?} at {} was stopped out earlier today", s.entry_price))
        }
        r => r,
    };

    // Publish the live state (strategy-tagged) regardless of outcome, same
    // contract as try_signal — the cockpit displays this.
    if let Some(nc) = nats {
        let state_msg = LiveModelState {
            symbol: symbol.to_string(),
            period_idx: next_period_idx,
            ts: Utc::now(),
            p_bullish: probs.p_bullish,
            p_break_vah: probs.p_break_vah,
            p_break_val: probs.p_break_val,
            p_return_poc: probs.p_return_poc,
            long_confidence: r_long.confidence,
            long_tier: r_long.tier_label.clone(),
            long_action: format!("{:?}", r_long.action),
            long_allowed: r_long.allowed,
            long_max_loss_ticks: r_long.max_loss_ticks,
            long_max_loss_dollars: r_long.max_loss_dollars,
            short_confidence: r_short.confidence,
            short_tier: r_short.tier_label.clone(),
            short_action: format!("{:?}", r_short.action),
            short_allowed: r_short.allowed,
            short_max_loss_ticks: r_short.max_loss_ticks,
            short_max_loss_dollars: r_short.max_loss_dollars,
            lean: format!("{direction:?}"),
            strategy: strategy_label.to_string(),
            // Entry trust only exists alongside an actual setup
            // (contracts/strategies.md, "Trust metric"): fade-poc's is the
            // POC-extension score — 50% at the prior POC, 100% a full stop
            // beyond it.
            entry_trust: match &result {
                SetupResult::Setup(s) =>
                    Some(fade::fade_trust(live_price, prior_levels.poc, (s.stop - s.entry_price).abs())),
                SetupResult::NoSetup(_) => None,
            },
            setup: match &result {
                SetupResult::Setup(s) => Some(LiveSetup {
                    direction: format!("{:?}", s.direction),
                    entry: s.entry_price.to_f64().unwrap_or(0.0),
                    stop: s.stop.to_f64().unwrap_or(0.0),
                    target: s.targets[0].price.to_f64().unwrap_or(0.0),
                }),
                SetupResult::NoSetup(_) => None,
            },
            locked: false, // set true below if this one actually gets locked
            reason: match &result {
                SetupResult::NoSetup(reason) => Some(reason.clone()),
                SetupResult::Setup(_) => None,
            },
        };
        if let Ok(payload) = serde_json::to_vec(&state_msg) {
            let _ = nc.publish(bilore_ml_rs::live_state::subject(symbol), payload.into()).await;
        }
    }

    let slot = if assume_immediate_fill { &mut state.fade } else { &mut state.fade_fill };

    let setup = match result {
        SetupResult::Setup(s) => s,
        SetupResult::NoSetup(reason) => {
            if slot.last_logged_reason.as_deref() != Some(reason.as_str()) {
                tracing::debug!("{symbol}: no {strategy_label} setup for period {next_period_idx}: {reason}");
                slot.last_logged_reason = Some(reason);
            }
            return;
        }
    };

    tracing::info!(
        "{symbol} LOCKED [{strategy_label}]: {:?} entry={} stop={} target={} (prior POC={}, live price {})",
        setup.direction, setup.entry_price, setup.stop, setup.targets[0].price,
        prior_levels.poc, if live_price > prior_levels.poc { "above" } else { "at/below" }
    );

    // Entry trust (contracts/strategies.md, "Trust metric"): how far price
    // extended beyond the prior POC relative to the stop distance.
    let trust = fade::fade_trust(live_price, prior_levels.poc, (setup.stop - setup.entry_price).abs());

    let mut trade = ShadowTrade::new(direction, setup.entry_price, setup.entry_price, setup.stop, Some(setup.targets[0].price), 1, true);
    if assume_immediate_fill {
        trade.outcome = Outcome::Entered;
        trade.entry_price = Some(setup.entry_price);
    }
    // else: leave it Pending — the per-tick shadow_trader::on_price loop
    // above already enters it on a real zone touch, no new logic needed.

    match db::insert_shadow_trade_v2(pool, state.today_ct, symbol, strategy_label, Some(trust), &trade).await {
        Ok(id) => slot.open = Some(OpenTrade { db_id: id, trade, trust, since: Utc::now() }),
        Err(e) => {
            // Same as try_signal: never alert a setup that isn't tracked.
            tracing::error!("{symbol}: insert_shadow_trade_v2 ({strategy_label}) failed, setup not tracked: {e}");
            return;
        }
    }

    if let Some(nc) = nats {
        let state_msg = LiveModelState {
            symbol: symbol.to_string(),
            period_idx: next_period_idx,
            ts: Utc::now(),
            p_bullish: probs.p_bullish,
            p_break_vah: probs.p_break_vah,
            p_break_val: probs.p_break_val,
            p_return_poc: probs.p_return_poc,
            long_confidence: r_long.confidence,
            long_tier: r_long.tier_label.clone(),
            long_action: format!("{:?}", r_long.action),
            long_allowed: r_long.allowed,
            long_max_loss_ticks: r_long.max_loss_ticks,
            long_max_loss_dollars: r_long.max_loss_dollars,
            short_confidence: r_short.confidence,
            short_tier: r_short.tier_label.clone(),
            short_action: format!("{:?}", r_short.action),
            short_allowed: r_short.allowed,
            short_max_loss_ticks: r_short.max_loss_ticks,
            short_max_loss_dollars: r_short.max_loss_dollars,
            lean: format!("{direction:?}"),
            strategy: strategy_label.to_string(),
            entry_trust: Some(trust),
            setup: Some(LiveSetup {
                direction: format!("{:?}", setup.direction),
                entry: setup.entry_price.to_f64().unwrap_or(0.0),
                stop: setup.stop.to_f64().unwrap_or(0.0),
                target: setup.targets[0].price.to_f64().unwrap_or(0.0),
            }),
            locked: true,
            reason: None,
        };
        if let Ok(payload) = serde_json::to_vec(&state_msg) {
            let _ = nc.publish(bilore_ml_rs::live_state::subject(symbol), payload.into()).await;
        }
    }

    sound::play(sound::AlertKind::Setup);
    let msg = format!(
        "🟢 <b>[V2][{strategy_label}] SETUP — {symbol}</b>\nDirection : <b>{:?}</b>\nEntry     : <b>{:.2}</b>\nStop      : {:.2}\nTarget    : {:.2}\nPrior POC : {:.2} (live price {})\nTrust     : {:.0}%",
        setup.direction, setup.entry_price, setup.stop, setup.targets[0].price, prior_levels.poc,
        if live_price > prior_levels.poc { "above" } else { "at/below" }, trust * 100.0
    );
    // MON-012: setups are logged, not sent to Telegram.
    tracing::info!("{}", msg.replace("<b>", "").replace("</b>", ""));
}

async fn notify(http: &reqwest::Client, bot_token: &str, chat_id: &str, text: &str) {
    tracing::info!("{}", text.replace('\n', " | "));
    if bot_token.is_empty() || chat_id.is_empty() {
        return;
    }
    if let Err(e) = telegram::send(http, bot_token, chat_id, text).await {
        tracing::error!("telegram send failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_short_slot() -> StrategySlot {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        let trade = ShadowTrade::new(Direction::Short, d("5812.25"), d("5812.25"), d("5822.25"), Some(d("5792.25")), 1, true);
        StrategySlot {
            open: Some(OpenTrade { db_id: 7, trade, trust: 0.7, since: DateTime::<Utc>::MIN_UTC }),
            last_checked_price: Some(d("5810.00")),
            last_logged_reason: Some("old".into()),
            stopped: Vec::new(),
        }
    }

    #[test]
    fn a_direction_flip_hands_back_the_invalidated_trade_and_re_arms_the_slot() {
        let mut slot = pending_short_slot();
        let ot = slot.invalidate_on_direction_flip(Direction::Long).expect("should invalidate");
        assert_eq!(ot.db_id, 7);
        assert_eq!(ot.trade.outcome, Outcome::Invalidated);
        assert!(slot.open.is_none());
        assert!(slot.is_armed(), "an unfilled, invalidated setup frees the slot for the next setup");
        assert_eq!(slot.last_checked_price, None);
        assert_eq!(slot.last_logged_reason, None);
    }

    #[test]
    fn the_same_direction_leaves_the_slot_untouched() {
        let mut slot = pending_short_slot();
        assert!(slot.invalidate_on_direction_flip(Direction::Short).is_none());
        assert!(slot.open.is_some());
        assert!(!slot.is_armed());
    }

    #[test]
    fn an_entered_trade_keeps_the_slot_locked_on_a_flip() {
        let mut slot = pending_short_slot();
        let ot = slot.open.as_mut().unwrap();
        ot.trade.outcome = Outcome::Entered;
        ot.trade.entry_price = ot.trade.entry_lo.into();
        assert!(slot.invalidate_on_direction_flip(Direction::Long).is_none());
        assert_eq!(slot.open.as_ref().unwrap().trade.outcome, Outcome::Entered);
        assert!(!slot.is_armed());
    }

    #[test]
    fn an_empty_slot_has_nothing_to_invalidate() {
        let mut slot = StrategySlot::default();
        assert!(slot.invalidate_on_direction_flip(Direction::Long).is_none());
        assert!(slot.is_armed());
    }

    #[test]
    fn flip_buffer_ticks_defaults_to_4_and_rejects_bad_values() {
        assert_eq!(flip_buffer_ticks(None), Decimal::from(4));
        assert_eq!(flip_buffer_ticks(Some("8")), Decimal::from(8));
        assert_eq!(flip_buffer_ticks(Some("0")), Decimal::ZERO);
        assert_eq!(flip_buffer_ticks(Some("abc")), Decimal::from(4));
        assert_eq!(flip_buffer_ticks(Some("-2")), Decimal::from(4));
    }

    // ---- re-arm after resolution (2026-09-29: no more one-trade-per-day) ----

    fn resolved(outcome: Outcome) -> StrategySlot {
        let mut slot = pending_short_slot();
        let ot = slot.open.as_mut().unwrap();
        ot.trade.outcome = outcome;
        slot
    }

    #[test]
    fn a_won_trade_frees_the_slot_for_the_next_setup() {
        let mut slot = resolved(Outcome::Won);
        let ot = slot.take_resolved().expect("resolved trade handed back");
        assert_eq!(ot.trade.outcome, Outcome::Won);
        assert!(slot.is_armed());
        assert_eq!(slot.last_checked_price, None, "next tick must be evaluated fresh");
        assert_eq!(slot.last_logged_reason, None);
    }

    #[test]
    fn lost_and_expired_trades_free_the_slot_too() {
        for outcome in [Outcome::Lost, Outcome::Expired] {
            let mut slot = resolved(outcome);
            assert!(slot.take_resolved().is_some());
            assert!(slot.is_armed());
        }
    }

    #[test]
    fn an_open_trade_keeps_the_slot_busy() {
        for outcome in [Outcome::Pending, Outcome::Entered] {
            let mut slot = resolved(outcome);
            assert!(slot.take_resolved().is_none());
            assert!(!slot.is_armed(), "one open trade per strategy per symbol at a time");
        }
    }

    #[test]
    fn an_empty_slot_is_armed_and_has_nothing_to_take() {
        let mut slot = StrategySlot::default();
        assert!(slot.is_armed());
        assert!(slot.take_resolved().is_none());
    }

    // ---- restore open trades on startup (restart must not duplicate) ----

    fn open_row(id: i32, strategy: &str, outcome: &str) -> db::OpenTradeRow {
        db::OpenTradeRow {
            id,
            strategy: strategy.into(),
            direction: "Short".into(),
            entry_lo: 7747.75,
            entry_hi: 7747.75,
            stop: 7751.75,
            target_1: Some(7735.0),
            entry_price: if outcome == "entered" { Some(7747.75) } else { None },
            outcome: outcome.into(),
            confidence: Some(0.53),
            signal_at: "2026-09-29T14:27:00Z".parse().unwrap(),
            session_date: chrono::NaiveDate::from_ymd_opt(2026, 9, 29).unwrap(),
        }
    }

    #[test]
    fn an_entered_row_restores_as_an_entered_trade_with_its_fill() {
        let ot = restore_open_trade(&open_row(42, "fade-poc", "entered")).expect("restored");
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(ot.db_id, 42);
        assert_eq!(ot.trade.outcome, Outcome::Entered);
        assert_eq!(ot.trade.direction, Direction::Short);
        assert_eq!(ot.trade.entry_price, Some(d("7747.75")));
        assert_eq!(ot.trade.stop, d("7751.75"));
        assert_eq!(ot.trade.target_1, Some(d("7735.00")));
        assert!((ot.trust - 0.53).abs() < 1e-9);
        assert_eq!(ot.since, "2026-09-29T14:27:00Z".parse::<DateTime<Utc>>().unwrap());
    }

    #[test]
    fn a_pending_row_restores_as_pending_still_waiting_for_its_fill() {
        let ot = restore_open_trade(&open_row(7, "fade-poc-fill", "pending")).expect("restored");
        assert_eq!(ot.trade.outcome, Outcome::Pending);
        assert_eq!(ot.trade.entry_price, None);
    }

    #[test]
    fn resolved_or_malformed_rows_are_not_restored() {
        assert!(restore_open_trade(&open_row(1, "ml-model", "won")).is_none());
        let mut bad = open_row(2, "ml-model", "entered");
        bad.direction = "Sideways".into();
        assert!(restore_open_trade(&bad).is_none());
    }

    #[test]
    fn only_the_newest_open_trade_per_strategy_is_restored() {
        // rows arrive newest first (ORDER BY signal_at DESC)
        let rows = vec![open_row(9, "ml-model", "entered"), open_row(5, "ml-model", "entered"), open_row(8, "fade-poc", "pending")];
        let restored = restore_slots(&rows);
        assert_eq!(restored.get("ml-model").map(|o| o.db_id), Some(9));
        assert_eq!(restored.get("fade-poc").map(|o| o.db_id), Some(8));
        assert_eq!(restored.len(), 2);
    }

    // ---- replay safety: startup replays ~12h of ticks ----

    #[test]
    fn a_trade_ignores_ticks_from_before_it_existed() {
        let mut ot = restore_open_trade(&open_row(1, "fade-poc", "entered")).unwrap();
        let before: DateTime<Utc> = "2026-09-29T14:00:00Z".parse().unwrap();
        let after: DateTime<Utc> = "2026-09-29T14:30:00Z".parse().unwrap();
        assert!(!ot.sees(before));
        assert!(ot.sees(after));
        ot.since = after;
        assert!(ot.sees(after), "the tick at the signal instant itself counts");
    }

    #[test]
    fn replayed_ticks_never_generate_setups() {
        let live_from: DateTime<Utc> = "2026-09-29T15:00:00Z".parse().unwrap();
        assert!(!may_signal("2026-09-29T14:59:59Z".parse().unwrap(), live_from));
        assert!(may_signal("2026-09-29T15:00:00Z".parse().unwrap(), live_from));
    }

    // ---- no re-take of a level after a stop (2026-09-30) ----

    #[test]
    fn a_stopped_out_trade_blocks_the_same_direction_at_the_same_entry() {
        let mut slot = resolved(Outcome::Lost);
        slot.take_resolved();
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert!(slot.is_blocked(Direction::Short, d("5812.25")), "same level, same direction");
        assert!(!slot.is_blocked(Direction::Long, d("5812.25")), "a retest from the other side is a different trade");
        assert!(!slot.is_blocked(Direction::Short, d("5815.00")), "another level is fine");
    }

    #[test]
    fn a_winning_or_expired_trade_blocks_nothing() {
        for outcome in [Outcome::Won, Outcome::Expired] {
            let mut slot = resolved(outcome);
            slot.take_resolved();
            assert!(!slot.is_blocked(Direction::Short, "5812.25".parse().unwrap()));
        }
    }

    #[test]
    fn stopped_levels_restored_from_the_db_block_after_a_restart() {
        let rows = vec![
            db::StoppedRow { strategy: "fade-poc".into(), direction: "Short".into(), entry_lo: 7747.75 },
            db::StoppedRow { strategy: "ml-model".into(), direction: "Long".into(), entry_lo: 7731.00 },
            db::StoppedRow { strategy: "fade-poc".into(), direction: "Sideways".into(), entry_lo: 1.0 },
        ];
        let by = stopped_levels_by_strategy(&rows);
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert_eq!(by.get("fade-poc"), Some(&vec![(Direction::Short, d("7747.75"))]));
        assert_eq!(by.get("ml-model"), Some(&vec![(Direction::Long, d("7731.00"))]));
    }

    // ---- SYS-006 volatility block (2026-10-04) ----

    fn ct(h: u32, m: u32) -> chrono::NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 10, 5).unwrap().and_hms_opt(h, m, 0).unwrap()
    }

    fn gate() -> VolGate {
        VolGate::new(bilore_core::volatility::Baseline::default(), Some(vec![]))
    }

    #[test]
    fn no_new_setup_during_a_block() {
        let slot = StrategySlot::default();
        assert_eq!(
            new_setup_check(&slot, &gate(), ct(8, 40)),
            Err(bilore_core::volatility::Block::Open(bilore_core::volatility::OpenKind::Rth))
        );
    }

    #[test]
    fn an_armed_slot_may_create_a_setup_when_quiet() {
        assert_eq!(new_setup_check(&StrategySlot::default(), &gate(), ct(10, 30)), Ok(true));
    }

    #[test]
    fn a_busy_slot_creates_nothing_with_or_without_a_block() {
        let slot = pending_short_slot();
        assert_eq!(new_setup_check(&slot, &gate(), ct(10, 30)), Ok(false));
        assert_eq!(new_setup_check(&slot, &gate(), ct(8, 40)), Ok(false));
    }

    #[test]
    fn pending_setup_still_fills_during_a_block() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        let mut slot = pending_short_slot();
        assert!(gate().may_open(ct(8, 40)).is_err(), "a block is on");
        let t = advance_open_trade(&mut slot, "2026-10-05T13:40:00Z".parse().unwrap(), d("5812.25"), d("0.25"), d("1.25"));
        assert_eq!(t, Some(shadow_trader::Transition::Entered));
    }

    #[test]
    fn open_position_still_exits_during_a_block() {
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        let mut slot = pending_short_slot();
        let ts: DateTime<Utc> = "2026-10-05T13:40:00Z".parse().unwrap();
        advance_open_trade(&mut slot, ts, d("5812.25"), d("0.25"), d("1.25"));
        assert!(gate().may_open(ct(8, 41)).is_err(), "a block is on");
        let t = advance_open_trade(&mut slot, ts + ChronoDuration::seconds(30), d("5822.25"), d("0.25"), d("1.25"));
        assert_eq!(t, Some(shadow_trader::Transition::Lost));
    }

    // ---- MON-012 Telegram policy (2026-10-07) ----

    #[test]
    fn only_won_and_lost_results_go_to_telegram() {
        assert!(result_goes_to_telegram(Outcome::Won));
        assert!(result_goes_to_telegram(Outcome::Lost));
        for o in [Outcome::Expired, Outcome::Invalidated, Outcome::Skipped, Outcome::Pending, Outcome::Entered] {
            assert!(!result_goes_to_telegram(o), "{o:?}");
        }
    }

    // ---- MON-008-R3: one-shot daily summary ----

    #[test]
    fn send_summary_flag_picks_the_day() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let today = NaiveDate::from_ymd_opt(2026, 10, 8).unwrap();
        assert_eq!(summary_request(&args(&["bilore-monitor", "--send-summary", "2026-10-07"]), today), Ok(NaiveDate::from_ymd_opt(2026, 10, 7)));
        assert_eq!(summary_request(&args(&["bilore-monitor", "--send-summary"]), today), Ok(Some(today)));
        assert_eq!(summary_request(&args(&["bilore-monitor"]), today), Ok(None));
        assert!(summary_request(&args(&["bilore-monitor", "--send-summary", "10/07"]), today).is_err());
    }

    // ---- MON-014: the summary lists the active strategies ----

    #[test]
    fn the_daily_summary_lists_the_active_strategies() {
        assert_eq!(SUMMARY_STRATEGIES, strategy::ACTIVE);
    }
}
