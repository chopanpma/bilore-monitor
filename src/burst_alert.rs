//! Burst alert for manual trading (MON-030, user request 2026-12-01) — pure;
//! `main.rs` keeps the last hour of classified ticks, asks once a second on
//! live ticks and sends the Telegram message.
//!
//! When the 5-minute move is 5+ pt and price has come back 1+ pt from that
//! move's extreme, alert the fade (Short after a move up, Long after a move
//! down) with five lights from the cockpit's pre-trade panel (same metrics,
//! `bilore_core::tape`, CORE-017). Noise is a light, not a condition: the
//! user's bursts at Noise 5+ won 71% (n=42).
//!
//! Evidence (the user's 612 trades Apr-Nov 27, the 11-24 outlier out): fading
//! a 5+ pt burst 1+ pt off its extreme won 67%, +$1,935 (n=36) Apr-Sep 14 and
//! 69%, +$1,901 (n=29) Sep 15-Nov 27. Taken mechanically, the same entries
//! lost (2026-11-27 rule search): the alert asks the user to look.

use bilore_core::market_structure::Direction;
use bilore_core::tape::{absorption_against, Activity, Metrics};
use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;

/// A 5-minute move of at least this many points...
pub const ALERT_BURST_PTS: i64 = 5;
/// ...with price at least this far back from its extreme.
pub const ALERT_PULLBACK_PTS: i64 = 1;
/// Noise under this (pt/min) is green.
pub const NOISE_CALM_PTS: i64 = 2;
/// Fading a move of this many points in the last hour is not green.
pub const AGAINST_HOUR_PTS: i64 = 15;
/// Minutes between two alerts of one symbol.
pub const REST_MINUTES: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Light {
    pub green: bool,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BurstAlert {
    pub fade: Direction,
    pub burst: Decimal,
    pub off: Decimal,
    pub lights: Vec<Light>,
}

impl BurstAlert {
    pub fn greens(&self) -> usize {
        self.lights.iter().filter(|l| l.green).count()
    }
}

/// `release`: the volatility gate's block right now (a release window, an
/// open or a spike), if any.
pub fn evaluate(m: &Metrics, release: Option<&str>) -> Option<BurstAlert> {
    let (burst, off) = (m.burst?, m.burst_off?);
    if burst.abs() < Decimal::from(ALERT_BURST_PTS) || off < Decimal::from(ALERT_PULLBACK_PTS) {
        return None;
    }
    let fade = if burst > Decimal::ZERO { Direction::Short } else { Direction::Long };
    let light = |green, text: String| Light { green, text };
    let side = if fade == Direction::Short { "short" } else { "long" };
    let against = Decimal::from(AGAINST_HOUR_PTS);
    let lights = vec![
        match m.activity {
            Some(Activity::Active(r)) => light(true, format!("Active: 30-min range {r:.2} pt")),
            Some(Activity::Quiet(r)) => light(false, format!("Quiet: 30-min range {r:.2} pt — your record 47% win")),
            None => light(false, "Activity: not enough recent ticks yet".to_string()),
        },
        match m.noise {
            Some(n) if n < Decimal::from(NOISE_CALM_PTS) => light(true, format!("Noise {n:.2} pt/min — a 2-pt stop has room")),
            Some(n) if n < Decimal::from(3) => light(false, format!("Noise {n:.2} pt/min — a 4-pt stop paid more")),
            Some(n) => light(false, format!("Noise {n:.2} pt/min — 1 lot, 4-pt stop, 4-pt target")),
            None => light(false, "Noise: not enough 1-minute bars yet".to_string()),
        },
        match m.move60 {
            Some(h) if (fade == Direction::Short && h >= against) || (fade == Direction::Long && h <= -against) => {
                light(false, format!("Last hour {h:+.2} pt — the {side} fades a 15+ pt hour (your record 56%)"))
            }
            Some(h) => light(true, format!("Last hour {h:+.2} pt")),
            None => light(false, "Last hour: not enough ticks yet".to_string()),
        },
        if absorption_against(m, fade) {
            light(false, format!("Flow toward the {side} isn't moving price (imbalance {:+.2})", m.imbalance5))
        } else {
            light(true, format!("No absorption against the {side} (imbalance {:+.2})", m.imbalance5))
        },
        match release {
            Some(r) => light(false, format!("{r} — the strategies take no new setups now")),
            None => light(true, "No release window".to_string()),
        },
    ];
    Some(BurstAlert { fade, burst, off, lights })
}

/// At most one alert per `REST_MINUTES`.
#[derive(Debug, Default)]
pub struct Throttle {
    last: Option<DateTime<Utc>>,
}

impl Throttle {
    /// True (and remembered) when an alert may go now.
    pub fn allow(&mut self, now: DateTime<Utc>) -> bool {
        if self.last.is_some_and(|t| now - t < Duration::minutes(REST_MINUTES)) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

pub fn message(symbol: &str, a: &BurstAlert, last: Decimal) -> String {
    let up = a.burst > Decimal::ZERO;
    let (arrow, ext, extreme) = if up { ("↑", "high", last + a.off) } else { ("↓", "low", last - a.off) };
    let fade = if a.fade == Direction::Short { "SHORT" } else { "LONG" };
    let mut msg = format!(
        "🔔 {symbol} Burst {arrow} {:+.2} pt in 5 min — fade = {fade}, {:.2} pt off the {ext} {extreme:.2} (last {last:.2})\n{} of {} green:",
        a.burst,
        a.off,
        a.greens(),
        a.lights.len()
    );
    for l in &a.lights {
        msg.push_str(&format!("\n{} {}", if l.green { "✅" } else { "⚠️" }, l.text));
    }
    msg.push_str("\nYour fades of a 5+ pt burst 1+ pt off: 68% won, +$3,836 (n=65, Apr–Nov). Taken mechanically the same entries lost — look at the chart before you click.");
    msg
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn metrics(burst: &str, off: &str) -> Metrics {
        Metrics {
            activity: Some(Activity::Active(d("14.00"))),
            burst: Some(d(burst)),
            burst_off: Some(d(off)),
            imbalance5: 0.0,
            move5: d(burst),
            move60: Some(d("5.00")),
            noise: Some(d("3.25")),
        }
    }

    #[test]
    fn a_five_point_burst_pulled_back_a_point_alerts_the_fade() {
        assert_eq!(evaluate(&metrics("6.50", "1.50"), None).map(|a| a.fade), Some(Direction::Short));
        assert_eq!(evaluate(&metrics("6.50", "0.50"), None), None);
        assert_eq!(evaluate(&metrics("4.50", "2.00"), None), None);
        let down = evaluate(&metrics("-7.00", "1.00"), None).unwrap();
        assert_eq!((down.fade, down.burst, down.off), (Direction::Long, d("-7.00"), d("1.00")));
        let quiet = Metrics { burst: None, burst_off: None, move5: d("2.00"), ..metrics("2.00", "0") };
        assert_eq!(evaluate(&quiet, None), None);
    }

    #[test]
    fn the_burst_alert_counts_its_green_lights() {
        let m = Metrics { move60: Some(d("20.00")), imbalance5: 0.40, ..metrics("6.50", "1.50") };
        let a = evaluate(&m, None).unwrap();
        let g: Vec<bool> = a.lights.iter().map(|l| l.green).collect();
        // Active, Noise 3.25, fading a 20-pt hour, absorption, release
        assert_eq!(g, [true, false, false, true, true], "{:?}", a.lights);
        assert_eq!(a.greens(), 3);
        let m = Metrics { activity: Some(Activity::Quiet(d("8.00"))), noise: Some(d("1.50")), ..metrics("6.50", "1.50") };
        let a = evaluate(&m, Some("CPI release")).unwrap();
        let g: Vec<bool> = a.lights.iter().map(|l| l.green).collect();
        assert_eq!(g, [false, true, true, true, false], "{:?}", a.lights);
        assert_eq!(a.greens(), 3);
        assert!(a.lights[4].text.contains("CPI release"), "{:?}", a.lights[4]);
    }

    #[test]
    fn the_burst_alert_rests_ten_minutes() {
        let t = |h, m, s| Utc.with_ymd_and_hms(2026, 12, 1, h, m, s).unwrap();
        let mut th = Throttle::default();
        assert!(th.allow(t(15, 0, 0)));
        assert!(!th.allow(t(15, 5, 0)));
        assert!(!th.allow(t(15, 9, 59)));
        assert!(th.allow(t(15, 10, 0)));
    }

    #[test]
    fn the_burst_alert_message_names_the_fade_and_the_lights() {
        // Active, Noise 3.25, fading a 20-pt hour, no absorption, no release: 3 of 5.
        let a = evaluate(&Metrics { move60: Some(d("20.00")), ..metrics("6.50", "1.50") }, None).unwrap();
        let msg = message("MESZ6", &a, d("7756.50"));
        for s in ["MESZ6", "Burst ↑ +6.50 pt in 5 min", "fade = SHORT", "1.50 pt off the high 7758.00", "3 of 5 green", "68%", "n=65"] {
            assert!(msg.contains(s), "{s:?} missing from:\n{msg}");
        }
        assert_eq!(msg.lines().filter(|l| l.starts_with("✅") || l.starts_with("⚠️")).count(), 5, "{msg}");
    }
}
