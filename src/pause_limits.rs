//! Pause limits (MON-029, user 2026-11-16) — pure; `main.rs` reads the
//! limits and the record and appends the section to the daily summary.
//!
//! A strategy is judged against its own backtest's worst case, not against
//! a bad week: fade-roll-overnight's year backtest lost 23 of 53 weeks, at
//! most 5 in a row, with a -$1,162.50 max drawdown. The summary only advises
//! a pause (`bilore disable <slug>`); it never disables.

use chrono::{Datelike, NaiveDate};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit {
    pub max_drawdown_usd: f64,
    pub max_losing_weeks: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub strategy: String,
    /// The running total minus its peak now (0 or negative).
    pub drawdown: f64,
    /// The trailing run of Monday-based weeks with a negative total.
    pub losing_weeks: usize,
    pub limit: Limit,
    pub broken: bool,
}

/// `[pause_limits.<slug>]` tables of trading_rules.toml.
pub fn read_limits(toml_text: &str) -> Result<Vec<(String, Limit)>, String> {
    let v: toml::Value = toml_text.parse().map_err(|e| format!("trading_rules.toml: {e}"))?;
    let Some(tables) = v.get("pause_limits").and_then(|t| t.as_table()) else {
        return Ok(Vec::new());
    };
    let num = |x: Option<&toml::Value>| match x {
        Some(toml::Value::Integer(i)) => Some(*i as f64),
        Some(toml::Value::Float(f)) => Some(*f),
        _ => None,
    };
    tables
        .iter()
        .map(|(slug, t)| {
            let dd = num(t.get("max_drawdown_usd")).filter(|d| *d > 0.0);
            let weeks = num(t.get("max_losing_weeks")).filter(|w| *w >= 1.0 && w.fract() == 0.0);
            match (dd, weeks) {
                (Some(dd), Some(w)) => Ok((slug.clone(), Limit { max_drawdown_usd: dd, max_losing_weeks: w as usize })),
                _ => Err(format!("[pause_limits.{slug}] needs max_drawdown_usd > 0 and a whole max_losing_weeks >= 1")),
            }
        })
        .collect()
}

/// `trades`: (session_date, pnl_dollars) of resolved shadow trades in order.
pub fn status(strategy: &str, trades: &[(NaiveDate, f64)], limit: Limit) -> Status {
    let (mut total, mut peak) = (0.0_f64, 0.0_f64);
    let mut weeks: Vec<(NaiveDate, f64)> = Vec::new();
    for &(d, usd) in trades {
        total += usd;
        peak = peak.max(total);
        let monday = d - chrono::Duration::days(d.weekday().num_days_from_monday() as i64);
        match weeks.last_mut() {
            Some((w, sum)) if *w == monday => *sum += usd,
            _ => weeks.push((monday, usd)),
        }
    }
    let drawdown = total - peak;
    let losing_weeks = weeks.iter().rev().take_while(|(_, sum)| *sum < 0.0).count();
    let broken = -drawdown >= limit.max_drawdown_usd || losing_weeks >= limit.max_losing_weeks;
    Status { strategy: strategy.to_string(), drawdown, losing_weeks, limit, broken }
}

/// "1,234.50"-style grouping for the summary.
fn grouped(v: f64, decimals: usize) -> String {
    let s = format!("{:.*}", decimals, v.abs());
    let (int, frac) = s.split_once('.').map(|(i, f)| (i.to_string(), format!(".{f}"))).unwrap_or((s.clone(), String::new()));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out + &frac
}

pub fn section(statuses: &[Status]) -> Option<String> {
    if statuses.is_empty() {
        return None;
    }
    let mut out = String::from("\n<b>Pause limits</b> (the backtest's worst case; pause when one is reached)\n");
    for st in statuses {
        let weeks = if st.losing_weeks == 1 { "1 losing week".to_string() } else { format!("{} losing weeks", st.losing_weeks) };
        let verdict = if st.broken {
            format!("⚠️ PAUSE: bilore disable {}, then re-validate the backtest", st.strategy)
        } else {
            "ok".to_string()
        };
        let sign = if st.drawdown < 0.0 { "−" } else { "" };
        out.push_str(&format!(
            "<b>{}</b>: drawdown {sign}${} of −${} · {weeks} in a row of {} · {verdict}\n",
            st.strategy,
            grouped(st.drawdown, 2),
            grouped(st.limit.max_drawdown_usd, 0),
            st.limit.max_losing_weeks
        ));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, m, d).unwrap()
    }

    #[test]
    fn pause_limits_are_read_per_strategy() {
        let toml = "[execution]\nlive = [\"fade-roll-overnight\"]\n\n[pause_limits.fade-roll-overnight]\nmax_drawdown_usd = 1200\nmax_losing_weeks = 6\n";
        assert_eq!(read_limits(toml).unwrap(), vec![("fade-roll-overnight".to_string(), Limit { max_drawdown_usd: 1200.0, max_losing_weeks: 6 })]);
        assert_eq!(read_limits("[execution]\nlive = []\n").unwrap(), vec![]);
        assert!(read_limits("[pause_limits.x]\nmax_drawdown_usd = 1200\nmax_losing_weeks = 0\n").is_err());
        assert!(read_limits("[pause_limits.x]\nmax_drawdown_usd = 1200\n").is_err(), "a missing value is an error, not no limit");
    }

    #[test]
    fn drawdown_and_losing_weeks_are_measured_from_the_record() {
        // Week of 11-02: +100, +200 (peak 300); 11-09: -120; 11-16: -80.
        let trades = [(day(11, 2), 100.0), (day(11, 4), 200.0), (day(11, 10), -60.0), (day(11, 11), -60.0), (day(11, 16), -80.0)];
        let loose = status("s", &trades, Limit { max_drawdown_usd: 250.0, max_losing_weeks: 3 });
        assert_eq!((loose.drawdown, loose.losing_weeks, loose.broken), (-200.0, 2, false));
        let tight = status("s", &trades, Limit { max_drawdown_usd: 150.0, max_losing_weeks: 2 });
        assert!(tight.broken);
        let mut recovered = trades.to_vec();
        recovered.push((day(11, 17), 100.0));
        let r = status("s", &recovered, Limit { max_drawdown_usd: 250.0, max_losing_weeks: 2 });
        assert_eq!((r.drawdown, r.losing_weeks, r.broken), (-100.0, 0, false), "11-16's week is now +$20: the run ends");
        assert_eq!(status("s", &[], Limit { max_drawdown_usd: 1.0, max_losing_weeks: 1 }).broken, false);
    }

    #[test]
    fn the_summary_section_advises_a_pause() {
        let limit = Limit { max_drawdown_usd: 1200.0, max_losing_weeks: 6 };
        let ok = Status { strategy: "fade-roll-overnight".into(), drawdown: -218.75, losing_weeks: 1, limit, broken: false };
        let bad = Status { strategy: "fade-roll-evening".into(), drawdown: -1250.0, losing_weeks: 2, limit, broken: true };
        let s = section(&[ok, bad]).unwrap();
        assert!(s.contains("<b>Pause limits</b>"), "{s}");
        assert!(s.contains("<b>fade-roll-overnight</b>: drawdown −$218.75 of −$1,200 · 1 losing week in a row of 6 · ok"), "{s}");
        assert!(s.contains("<b>fade-roll-evening</b>: drawdown −$1,250.00 of −$1,200 · 2 losing weeks in a row of 6 · ⚠️ PAUSE: bilore disable fade-roll-evening, then re-validate the backtest"), "{s}");
        assert_eq!(section(&[]), None);
    }
}
