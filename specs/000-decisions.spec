# bilore-monitor decision log — ported to DecisionSpec 2026-10-03.
#
# Sources: docs/INDEX.md and docs/*.md, module docs (//!) of src/*.rs, the
# tests. Accepted decisions delegate (tests/glue) to the exact cargo test that
# pins them (`# delegates:`; main.rs tests run with `--bin bilore-monitor`).
# Proposed decisions are true of the code but unpinned: red rows = work queue.

model {
  container postgres "Postgres tick_trades / session_profiles / shadow_trades_v2"
  container monitor "bilore-monitor (headless shadow trader)"
  container ml_rs "bilore-ml-rs (predict, risk, trade_setup, poc_anchor)"
  container core "bilore-core (fade, shadow_trader, strategy)"
  container nats "NATS bilore.monitor.{symbol}.model"
  container telegram "Telegram bot (shared with v1)"

  rel monitor -> postgres: "polls ticks, writes shadow_trades_v2"
  rel monitor -> ml_rs: "live model read and setups"
  rel monitor -> core: "strategy rules and trade state machine"
  rel monitor -> nats: "publishes LiveModelState"
  rel monitor -> telegram: "[V2] setup/result/summary messages"

  flow tick_to_shadow_trade {
    postgres -> monitor: "new ticks"
    alt slot_armed {
      monitor -> postgres: "INSERT pending shadow trade"
      monitor -> telegram: "[V2] SETUP"
    } else {
      monitor -> postgres: "UPDATE entered / won / lost / invalidated"
      monitor -> telegram: "[V2] result"
    }
  }
}

decision MON-001 "The monitor runs v1's real pipeline live in shadow mode, retrained at start and every Chicago day rollover, instead of trusting its backtests" {
  status: proposed
  context: "Built 2026-09-08 after daily_plans was found orphaned since 2026-06-18. Two backtests of the faithful Rust port came back at 76.3% and 74.1% win rate (after two look-ahead fixes), well above v1's real forward record of 61.3%, and could not be verified clean; the decision was to trust forward-only live results and run the port in shadow mode. The model retrains from load_periods at start and on every CT day rollover, keeping yesterday's model if a retrain fails (v1's 'retrain every run' convention)."
  consequences: "+ live results no backtest bug can taint. - evidence accrues only at market speed. - training still reads the DB tables bilore-ml-rs found ~70% wrong before September 2026 (ML-004). - main.rs wiring is untested."
}

spec MON-001 {
  requirement MON-001-R1 (EARS) {
    text: "WHEN the Chicago date rolls over THEN the monitor SHALL retrain the model from load_periods and SHALL keep the previous model if retraining fails"
    layers: [unit]
    scenarios: [day_rollover_retrains_and_keeps_old_model_on_failure]
  }
  scenario day_rollover_retrains_and_keeps_old_model_on_failure {
    given: "a trained model and a failing load_periods"
    when: "the CT date rolls over"
    then: "the previous model is still used"
  }
}

decision MON-002 "Each strategy owns one slot: one open shadow trade at a time, re-armed as soon as it resolves or a pending setup is invalidated, with no daily cap" {
  status: accepted
  context: "User rules (2026-09/10): re-arm immediately, no daily cap. A pending setup is invalidated when the strategy's direction flips past the 4-tick buffer (FADE_FLIP_BUFFER_TICKS, default 4) so chop at the POC does not cancel and re-lock every few ticks; an entered trade is only ended by its stop or target."
  consequences: "+ a strategy can take several trades a day, each recorded. + a stale direction never fills. - more trades per day means faster but noisier trust evidence."
}

spec MON-002 {
  requirement MON-002-R1 (EARS) {
    text: "WHEN a strategy's trade resolves (won, lost or expired) THEN its slot SHALL hand the trade back and be armed for the next setup"
    layers: [unit]
    scenarios: [a_won_trade_frees_the_slot_for_the_next_setup, lost_and_expired_trades_free_the_slot_too, an_open_trade_keeps_the_slot_busy, an_empty_slot_is_armed_and_has_nothing_to_take]
  }
  requirement MON-002-R2 (EARS) {
    text: "WHEN the direction flips past the flip buffer THEN a pending trade SHALL be invalidated and the slot re-armed, while an entered trade SHALL keep the slot locked"
    layers: [unit]
    scenarios: [a_direction_flip_hands_back_the_invalidated_trade_and_re_arms_the_slot, an_entered_trade_keeps_the_slot_locked_on_a_flip, the_same_direction_leaves_the_slot_untouched, an_empty_slot_has_nothing_to_invalidate, flip_buffer_ticks_defaults_to_4_and_rejects_bad_values]
  }
  scenario a_won_trade_frees_the_slot_for_the_next_setup {
    given: "a slot holding a Won trade"
    when: "take_resolved runs"
    then: "the trade is handed back, the slot is armed and the next tick is evaluated fresh"
    # delegates: --bin bilore-monitor tests::a_won_trade_frees_the_slot_for_the_next_setup
  }
  scenario lost_and_expired_trades_free_the_slot_too {
    given: "slots holding a Lost and an Expired trade"
    when: "take_resolved runs"
    then: "each slot is armed"
    # delegates: --bin bilore-monitor tests::lost_and_expired_trades_free_the_slot_too
  }
  scenario an_open_trade_keeps_the_slot_busy {
    given: "a slot with an open trade"
    when: "is_armed is checked"
    then: "false"
    # delegates: --bin bilore-monitor tests::an_open_trade_keeps_the_slot_busy
  }
  scenario an_empty_slot_is_armed_and_has_nothing_to_take {
    given: "an empty slot"
    when: "is_armed and take_resolved run"
    then: "armed, nothing to take"
    # delegates: --bin bilore-monitor tests::an_empty_slot_is_armed_and_has_nothing_to_take
  }
  scenario a_direction_flip_hands_back_the_invalidated_trade_and_re_arms_the_slot {
    given: "a slot with pending Short trade 7"
    when: "invalidate_on_direction_flip sees Long"
    then: "trade 7 comes back Invalidated and the slot is armed"
    # delegates: --bin bilore-monitor tests::a_direction_flip_hands_back_the_invalidated_trade_and_re_arms_the_slot
  }
  scenario an_entered_trade_keeps_the_slot_locked_on_a_flip {
    given: "a slot with an Entered Short"
    when: "invalidate_on_direction_flip sees Long"
    then: "nothing is invalidated and the slot stays locked"
    # delegates: --bin bilore-monitor tests::an_entered_trade_keeps_the_slot_locked_on_a_flip
  }
  scenario the_same_direction_leaves_the_slot_untouched {
    given: "a slot with a pending Short"
    when: "invalidate_on_direction_flip sees Short"
    then: "nothing changes"
    # delegates: --bin bilore-monitor tests::the_same_direction_leaves_the_slot_untouched
  }
  scenario an_empty_slot_has_nothing_to_invalidate {
    given: "an empty slot"
    when: "invalidate_on_direction_flip runs"
    then: "None"
    # delegates: --bin bilore-monitor tests::an_empty_slot_has_nothing_to_invalidate
  }
  scenario flip_buffer_ticks_defaults_to_4_and_rejects_bad_values {
    given: "FADE_FLIP_BUFFER_TICKS unset, negative or unparsable"
    when: "flip_buffer_ticks runs"
    then: "4"
    # delegates: --bin bilore-monitor tests::flip_buffer_ticks_defaults_to_4_and_rejects_bad_values
  }
}

decision MON-003 "A level that stopped a strategy out is not re-taken in the same direction, and the block survives a restart" {
  status: accepted
  context: "User rule (2026-09/10, simulated first in bilore-ml-rs 404a7c9): after a stop, the same level in the same direction is not taken again; a retest from the other side is a different trade. Won and expired trades block nothing. Stopped levels are rebuilt from shadow_trades_v2 at start so a restart cannot reopen them. Applies to fade-poc, fade-poc-globex and fade-roll-*."
  consequences: "+ no revenge entries at a level that just failed. - a level that fails once is out for the rest of its session even if conditions change."
}

spec MON-003 {
  requirement MON-003-R1 (EARS) {
    text: "WHEN a trade is stopped out THEN the same strategy SHALL not take the same entry level in the same direction again, and SHALL still take the other direction or another level"
    layers: [unit]
    scenarios: [a_stopped_out_trade_blocks_the_same_direction_at_the_same_entry, a_winning_or_expired_trade_blocks_nothing, a_level_stopped_out_this_session_is_not_retaken_in_that_direction, a_stopped_level_is_not_retaken_in_the_same_direction]
  }
  requirement MON-003-R2 (EARS) {
    text: "WHEN the monitor restarts THEN stopped levels SHALL be restored per strategy from shadow_trades_v2, ignoring rows with an unknown direction"
    layers: [unit]
    scenarios: [stopped_levels_restored_from_the_db_block_after_a_restart]
  }
  scenario a_stopped_out_trade_blocks_the_same_direction_at_the_same_entry {
    given: "a Short stopped out at 5812.25"
    when: "is_blocked is checked"
    then: "Short 5812.25 blocked; Long 5812.25 and Short 5815.00 allowed"
    # delegates: --bin bilore-monitor tests::a_stopped_out_trade_blocks_the_same_direction_at_the_same_entry
  }
  scenario a_winning_or_expired_trade_blocks_nothing {
    given: "a Won and an Expired trade at 5812.25"
    when: "is_blocked is checked for Short 5812.25"
    then: "not blocked"
    # delegates: --bin bilore-monitor tests::a_winning_or_expired_trade_blocks_nothing
  }
  scenario a_level_stopped_out_this_session_is_not_retaken_in_that_direction {
    given: "a fade-poc-globex level stopped out this session"
    when: "globex_setup is computed again"
    then: "that level in that direction is skipped"
    # delegates: globex::tests::a_level_stopped_out_this_session_is_not_retaken_in_that_direction
  }
  scenario a_stopped_level_is_not_retaken_in_the_same_direction {
    given: "a fade-roll level stopped out"
    when: "the rolling setup is computed again"
    then: "that level in that direction is skipped"
    # delegates: rolling::tests::a_stopped_level_is_not_retaken_in_the_same_direction
  }
  scenario stopped_levels_restored_from_the_db_block_after_a_restart {
    given: "stopped rows fade-poc Short 7747.75, ml-model Long 7731, fade-poc Sideways"
    when: "stopped_levels_by_strategy runs"
    then: "fade-poc blocks Short 7747.75, ml-model Long 7731, the Sideways row is ignored"
    # delegates: --bin bilore-monitor tests::stopped_levels_restored_from_the_db_block_after_a_restart
  }
}

decision MON-004 "On restart the monitor restores each strategy's newest open trade and replays the day's ticks without ever generating a setup from replayed ticks" {
  status: accepted
  context: "The monitor is restarted by the bilore launcher whenever its binary is rebuilt (2026-10-02). Restoring from shadow_trades_v2 keeps one trade per slot; a restored trade only sees ticks from its signal instant on; setups may only fire on ticks at or after the live start, so catching up never fabricates trades."
  consequences: "+ restarts mid-session are safe for the record. - a setup that would have fired during downtime is never taken."
}

spec MON-004 {
  requirement MON-004-R1 (EARS) {
    text: "WHEN the monitor restarts THEN it SHALL restore only the newest pending or entered trade per strategy, and SHALL not restore resolved or malformed rows"
    layers: [unit]
    scenarios: [only_the_newest_open_trade_per_strategy_is_restored, a_pending_row_restores_as_pending_still_waiting_for_its_fill, an_entered_row_restores_as_an_entered_trade_with_its_fill, resolved_or_malformed_rows_are_not_restored]
  }
  requirement MON-004-R2 (EARS) {
    text: "WHEN ticks older than the live start are replayed THEN they SHALL never generate a setup, and a restored trade SHALL ignore ticks from before its signal instant"
    layers: [unit]
    scenarios: [replayed_ticks_never_generate_setups, a_trade_ignores_ticks_from_before_it_existed]
  }
  scenario only_the_newest_open_trade_per_strategy_is_restored {
    given: "rows ml-model 9 and 5 (entered) and fade-poc 8 (pending), newest first"
    when: "restore_slots runs"
    then: "ml-model restores 9 and fade-poc 8; two slots"
    # delegates: --bin bilore-monitor tests::only_the_newest_open_trade_per_strategy_is_restored
  }
  scenario a_pending_row_restores_as_pending_still_waiting_for_its_fill {
    given: "a pending row"
    when: "restore_open_trade runs"
    then: "a Pending trade with no fill"
    # delegates: --bin bilore-monitor tests::a_pending_row_restores_as_pending_still_waiting_for_its_fill
  }
  scenario an_entered_row_restores_as_an_entered_trade_with_its_fill {
    given: "an entered row with a fill price"
    when: "restore_open_trade runs"
    then: "an Entered trade with that fill"
    # delegates: --bin bilore-monitor tests::an_entered_row_restores_as_an_entered_trade_with_its_fill
  }
  scenario resolved_or_malformed_rows_are_not_restored {
    given: "won/lost rows and malformed rows"
    when: "restore_open_trade runs"
    then: "None"
    # delegates: --bin bilore-monitor tests::resolved_or_malformed_rows_are_not_restored
  }
  scenario replayed_ticks_never_generate_setups {
    given: "live start 15:00:00 UTC"
    when: "may_signal checks 14:59:59 and 15:00:00"
    then: "false then true"
    # delegates: --bin bilore-monitor tests::replayed_ticks_never_generate_setups
  }
  scenario a_trade_ignores_ticks_from_before_it_existed {
    given: "a restored trade whose signal instant is 14:30 UTC"
    when: "sees runs for 14:00 and 14:30"
    then: "false then true (the signal instant itself counts)"
    # delegates: --bin bilore-monitor tests::a_trade_ignores_ticks_from_before_it_existed
  }
}

decision MON-005 "The prior RTH levels the strategies trade against are rebuilt from recorded 08:30-15:00 CT ticks, not read from session_profiles" {
  status: accepted
  context: "2026-10-02: tpo-builder's RTH session had no end, so the session_profiles row absorbed post-close and early-Globex trades. 10-01 true RTH POC/VAH/VAL 7690/7723.25/7677.25; the row read 7730/7739/7693.50 by evening, and the RTH strategies load it at midnight. Ticks are recorded all session (tick_recorder watchdog, 09-30), so levels.rs builds the profile itself, like the tick backtests. tpo-builder was fixed the same day (TPO-001) and repair_session_profiles corrected the stored rows."
  consequences: "+ the live strategies use exactly the backtested profile. - a session not fully recorded yields no levels (the strategy sits out) rather than wrong ones."
}

spec MON-005 {
  requirement MON-005-R1 (EARS) {
    text: "WHEN prior RTH levels are built THEN they SHALL come from ticks between 08:30 and 15:00 CT, and SHALL be None unless the recording spans the whole session"
    layers: [unit]
    scenarios: [a_fully_recorded_session_gives_its_poc_and_value_area, a_partly_recorded_session_is_not_trusted, no_ticks_no_levels]
  }
  scenario a_fully_recorded_session_gives_its_poc_and_value_area {
    given: "ticks recorded from 08:30 to 14:59 CT"
    when: "levels::rth_levels_from_ticks runs"
    then: "it returns that session's POC, VAH and VAL"
    # delegates: levels::tests::a_fully_recorded_session_gives_its_poc_and_value_area
  }
  scenario a_partly_recorded_session_is_not_trusted {
    given: "a recording starting 09:10, and one stopping 13:00"
    when: "rth_levels_from_ticks runs"
    then: "None for both"
    # delegates: levels::tests::a_partly_recorded_session_is_not_trusted
  }
  scenario no_ticks_no_levels {
    given: "no ticks"
    when: "rth_levels_from_ticks runs"
    then: "None"
    # delegates: levels::tests::no_ticks_no_levels
  }
}

decision MON-006 "fade-poc-globex fades toward the just-finished RTH POC during Globex with the backtested geometry: entry 6 ticks past VAH/VAL, 60-tick stop, 2R target, no model gate" {
  status: accepted
  context: "2026-09-30: live rule = backtested rule (bilore-ml-rs backtest_poc_geometry, Globex GA). Short above the POC entering at VAH + 6 ticks, Long at or below entering at VAL - 6 ticks; stop and target from poc_anchor::apply_geometry. Globex hours (17:00-08:30 CT) belong to the NEXT trading day, Friday evening to Monday."
  consequences: "+ its own scoreboard (slug fade-poc-globex) independent of the RTH strategies. - a 60-tick stop is $75 per MES contract. - far from every level there is no setup."
}

spec MON-006 {
  requirement MON-006-R1 (EARS) {
    text: "WHEN price is above the prior RTH POC during Globex THEN globex_setup SHALL sell at VAH + 6 ticks with a 60-tick stop and a 2R target, and below or at it SHALL buy at VAL - 6 ticks"
    layers: [unit]
    scenarios: [above_the_poc_it_sells_at_the_vah_with_a_60_tick_stop_and_2r_target, below_the_poc_it_buys_at_the_val, far_above_every_level_there_is_no_setup]
  }
  requirement MON-006-R2 (EARS) {
    text: "WHEN a Globex timestamp is mapped THEN globex_session SHALL return the next trading day, and None during RTH and the 16:00-17:00 CT halt"
    layers: [unit]
    scenarios: [globex_hours_map_to_the_next_trading_day]
  }
  scenario above_the_poc_it_sells_at_the_vah_with_a_60_tick_stop_and_2r_target {
    given: "price 7740 above the prior POC"
    when: "globex::globex_setup runs"
    then: "Short at VAH 7746.50 (VAH + 6 ticks), stop 7761.50, target 7716.50"
    # delegates: globex::tests::above_the_poc_it_sells_at_the_vah_with_a_60_tick_stop_and_2r_target
  }
  scenario below_the_poc_it_buys_at_the_val {
    given: "price 7728 below the prior POC"
    when: "globex_setup runs"
    then: "Long at 7721.25 (VAL - 6 ticks), stop 7706.25, target 7751.25"
    # delegates: globex::tests::below_the_poc_it_buys_at_the_val
  }
  scenario far_above_every_level_there_is_no_setup {
    given: "price far above every prior level"
    when: "globex_setup runs"
    then: "None"
    # delegates: globex::tests::far_above_every_level_there_is_no_setup
  }
  scenario globex_hours_map_to_the_next_trading_day {
    given: "Tue 20:00, Wed 03:00, Fri 18:00, Wed 10:00 and 16:30 CT"
    when: "globex_session runs"
    then: "Wed, Wed, Mon, None (RTH), None (halt)"
    # delegates: globex::tests::globex_hours_map_to_the_next_trading_day
  }
}

decision MON-007 "fade-roll-* replicate the user's own style with rolling levels: fade toward the POC of the last 16 completed 30-min periods, one strategy per trading window" {
  status: accepted
  context: "2026-10-02, from the user's 09-28..10-02 fills. Windows (CT): evening 17:00-02:00 and overnight 02:00-08:30 at 48-tick stop / 1R, RTH 08:30-15:00 at 40 ticks / 0.75R. N=16 was best or near-best in every window of bilore-ml-rs backtest_rolling_levels; only overnight was positive there (+2.3 ticks/trade, both halves). The window is continuous across sessions and resets after a 3h+ gap. Evening trades are stored under the next trading day."
  consequences: "+ each window has its own scoreboard, so the overnight edge is not diluted. - evening and RTH were not positive in the backtest; they run to gather forward evidence."
}

spec MON-007 {
  requirement MON-007-R1 (EARS) {
    text: "WHEN a time is classified THEN window_of SHALL return Evening for 17:00-02:00, Overnight for 02:00-08:30, Rth for 08:30-15:00 CT and None for 15:00-17:00"
    layers: [unit]
    scenarios: [windows_split_the_day_at_17_02_08_30_and_15, the_three_strategies_use_16_periods_and_their_geometry, evening_trades_are_stored_under_the_next_trading_day]
  }
  requirement MON-007-R2 (EARS) {
    text: "WHEN rolling levels are snapshotted THEN only completed 30-min periods SHALL count, merged over the last N, and a gap of 3 hours or more SHALL reset the window"
    layers: [unit]
    scenarios: [only_completed_periods_count, the_snapshot_merges_the_last_n_periods_with_their_high_and_low, a_gap_of_three_hours_or_more_resets_the_window]
  }
  requirement MON-007-R3 (EARS) {
    text: "WHEN price is above the rolling POC THEN the setup SHALL sell at the nearest rolling level above, and above the rolling value area at the rolling high"
    layers: [unit]
    scenarios: [above_the_rolling_poc_it_sells_at_the_nearest_level_above, above_the_value_area_the_rolling_high_is_the_entry]
  }
  scenario windows_split_the_day_at_17_02_08_30_and_15 {
    given: "17:00, 01:59, 02:00, 08:29, 08:30, 14:59, 15:00 and 16:59 CT"
    when: "rolling::window_of runs"
    then: "Evening, Evening, Overnight, Overnight, Rth, Rth, None, None"
    # delegates: rolling::tests::windows_split_the_day_at_17_02_08_30_and_15
  }
  scenario the_three_strategies_use_16_periods_and_their_geometry {
    given: "rolling::configs()"
    when: "it is inspected"
    then: "all use 16 periods; the second is Overnight; RTH is 40 ticks / 0.75R"
    # delegates: rolling::tests::the_three_strategies_use_16_periods_and_their_geometry
  }
  scenario evening_trades_are_stored_under_the_next_trading_day {
    given: "an evening-window trade"
    when: "its trading date is computed"
    then: "it is the next trading day"
    # delegates: rolling::tests::evening_trades_are_stored_under_the_next_trading_day
  }
  scenario only_completed_periods_count {
    given: "a tick at 20:05 CT, then one at 20:31"
    when: "snapshot(1) runs after each"
    then: "None while 20:00 is open; then POC/high/low 100.00; snapshot(2) None"
    # delegates: rolling::tests::only_completed_periods_count
  }
  scenario the_snapshot_merges_the_last_n_periods_with_their_high_and_low {
    given: "several completed periods"
    when: "snapshot(n) runs"
    then: "the last n periods are merged into one profile with their high and low"
    # delegates: rolling::tests::the_snapshot_merges_the_last_n_periods_with_their_high_and_low
  }
  scenario a_gap_of_three_hours_or_more_resets_the_window {
    given: "Friday 15:55/16:00 ticks, then Sunday 17:00"
    when: "snapshot(1) runs after Sunday's tick"
    then: "None: the weekend gap started a fresh window"
    # delegates: rolling::tests::a_gap_of_three_hours_or_more_resets_the_window
  }
  scenario above_the_rolling_poc_it_sells_at_the_nearest_level_above {
    given: "price above the rolling POC"
    when: "the rolling setup is computed"
    then: "a Short at the nearest rolling level above"
    # delegates: rolling::tests::above_the_rolling_poc_it_sells_at_the_nearest_level_above
  }
  scenario above_the_value_area_the_rolling_high_is_the_entry {
    given: "price above the rolling value area"
    when: "the rolling setup is computed"
    then: "the entry is the rolling high"
    # delegates: rolling::tests::above_the_value_area_the_rolling_high_is_the_entry
  }
}

decision MON-008 "A daily Telegram summary is sent once per weekday in the hour after the 15:00 CT close, per strategy, with the same gate code as bilore-backtest-gate" {
  status: accepted
  context: "User request 2026-09-28; switched off 2026-10-07 (MON-012) and back on 2026-10-08 at the user's request, as the one alert besides won/lost results and the value-area alert. Due 15:00-16:00 CT on the Chicago wall clock (survives DST); a late restart sends nothing stale. Per strategy: today's and this week's (Monday..today) trades, win rate, P&L, and the cumulative go-live gate line computed with bilore_backtest::gate so the two reports can never disagree."
  consequences: "+ one glance per day at every scoreboard. - a monitor down for the whole hour skips that day's summary."
}

spec MON-008 {
  requirement MON-008-R1 (EARS) {
    text: "WHEN the Chicago time is between 15:00 and 16:00 on a weekday and today's summary was not sent THEN summary_due SHALL return today; otherwise None"
    layers: [unit]
    scenarios: [due_right_at_the_rth_close_on_a_weekday, not_due_before_the_close, not_due_after_the_one_hour_window, not_due_on_weekends, not_due_twice_the_same_day, uses_chicago_wall_clock_after_dst_ends]
  }
  requirement MON-008-R2 (EARS) {
    text: "WHEN the summary is built THEN each strategy SHALL show today's rows, Monday-to-today rows and the cumulative gate line"
    layers: [unit]
    scenarios: [today_line_counts_only_todays_rows, week_line_covers_monday_through_today_and_excludes_last_week, total_line_shows_the_cumulative_gate, a_strategy_with_no_trades_says_so_for_today_and_week]
  }
  requirement MON-008-R3 (EARS) {
    text: "WHEN bilore-monitor is started with --send-summary [YYYY-MM-DD] THEN it SHALL send that day's summary (today when no date is given) once and exit, and SHALL refuse an unreadable date"
    layers: [unit]
    scenarios: [send_summary_flag_picks_the_day]
  }
  scenario send_summary_flag_picks_the_day {
    given: "arguments --send-summary 2026-10-07, --send-summary alone, no flag, and --send-summary 10/07"
    when: "summary_request parses them on 2026-10-08"
    then: "2026-10-07, 2026-10-08, none, and an error"
    # delegates: --bin bilore-monitor tests::send_summary_flag_picks_the_day
  }
  scenario due_right_at_the_rth_close_on_a_weekday {
    given: "Monday 2026-09-28 15:00 CT, nothing sent"
    when: "daily_summary::summary_due runs"
    then: "2026-09-28"
    # delegates: daily_summary::tests::due_right_at_the_rth_close_on_a_weekday
  }
  scenario not_due_before_the_close {
    given: "a weekday before 15:00 CT"
    when: "summary_due runs"
    then: "None"
    # delegates: daily_summary::tests::not_due_before_the_close
  }
  scenario not_due_after_the_one_hour_window {
    given: "16:00 CT, nothing sent"
    when: "summary_due runs"
    then: "None"
    # delegates: daily_summary::tests::not_due_after_the_one_hour_window
  }
  scenario not_due_on_weekends {
    given: "a Saturday at 15:00 CT"
    when: "summary_due runs"
    then: "None"
    # delegates: daily_summary::tests::not_due_on_weekends
  }
  scenario not_due_twice_the_same_day {
    given: "today's summary already sent"
    when: "summary_due runs at 15:30 CT"
    then: "None"
    # delegates: daily_summary::tests::not_due_twice_the_same_day
  }
  scenario uses_chicago_wall_clock_after_dst_ends {
    given: "2026-12-01 (CST) at 15:00 and 14:30 CT"
    when: "summary_due runs"
    then: "due at 15:00, not at 14:30"
    # delegates: daily_summary::tests::uses_chicago_wall_clock_after_dst_ends
  }
  scenario today_line_counts_only_todays_rows {
    given: "rows from today and earlier"
    when: "the today line is built"
    then: "only today's rows count"
    # delegates: daily_summary::tests::today_line_counts_only_todays_rows
  }
  scenario week_line_covers_monday_through_today_and_excludes_last_week {
    given: "rows from this week and last week"
    when: "the week line is built"
    then: "only Monday through today count"
    # delegates: daily_summary::tests::week_line_covers_monday_through_today_and_excludes_last_week
  }
  scenario total_line_shows_the_cumulative_gate {
    given: "a strategy's resolved history"
    when: "the summary is built"
    then: "the total line shows the gate result"
    # delegates: daily_summary::tests::total_line_shows_the_cumulative_gate
  }
  scenario a_strategy_with_no_trades_says_so_for_today_and_week {
    given: "a strategy with no rows"
    when: "the summary is built"
    then: "today and week say no trades"
    # delegates: daily_summary::tests::a_strategy_with_no_trades_says_so_for_today_and_week
  }
}

decision MON-009 "Tick size and value come from the contract root's real CME spec; an unrecognized root falls back to MES" {
  status: accepted
  context: "Found live: MNQZ6 shadow trades were computing PnL and max-loss at MES's $1.25/tick instead of MNQ's $0.50 (2.5x overstatement). economics.rs matches an explicit root prefix, not trailing-character stripping, because CME month codes overlap root letters (MNQ's Q is August)."
  consequences: "+ P&L is right for MES, MNQ and MGC. - an unlisted root (e.g. NQ, $5/tick) silently gets MES economics; with MES-only trading (BT-002) this is latent, not live."
}

spec MON-009 {
  requirement MON-009-R1 (EARS) {
    text: "WHEN tick economics are looked up THEN MES SHALL be 0.25/$1.25, MNQ 0.25/$0.50, MGC its own spec, and an unrecognized root SHALL get MES's"
    layers: [unit]
    scenarios: [mes_contract_has_1_25_tick_value, mnq_contract_has_the_distinct_0_50_tick_value, mgc_contract_has_its_own_tick_size_and_value, unrecognized_root_falls_back_to_mes_economics]
  }
  scenario mes_contract_has_1_25_tick_value {
    given: "MESZ6"
    when: "economics::tick_economics runs"
    then: "tick 0.25, value $1.25"
    # delegates: economics::tests::mes_contract_has_1_25_tick_value
  }
  scenario mnq_contract_has_the_distinct_0_50_tick_value {
    given: "MNQZ6"
    when: "tick_economics runs"
    then: "value $0.50"
    # delegates: economics::tests::mnq_contract_has_the_distinct_0_50_tick_value
  }
  scenario mgc_contract_has_its_own_tick_size_and_value {
    given: "an MGC contract"
    when: "tick_economics runs"
    then: "MGC's tick size and value"
    # delegates: economics::tests::mgc_contract_has_its_own_tick_size_and_value
  }
  scenario unrecognized_root_falls_back_to_mes_economics {
    given: "NQZ6"
    when: "tick_economics runs"
    then: "0.25 / $1.25"
    # delegates: economics::tests::unrecognized_root_falls_back_to_mes_economics
  }
}

decision MON-010 "v2 alerts share v1's Telegram bot but are prefixed [V2], and use local sounds that never overlap v1's" {
  status: accepted
  context: "telegram.rs reuses TELEGRAM_BOT_TOKEN/TELEGRAM_CHAT_ID from bilore-ml/.env so one chat carries both streams; the [V2] prefix tells them apart. sound.rs mirrors morning_prep.py's _alert_zone with entirely different afplay sounds (v1 uses Funk, Glass, Hero, Ping), so a v2 alert is recognisable by ear."
  consequences: "+ no second bot to manage. - both streams interleave in one chat. - sounds are macOS-only (afplay)."
}

spec MON-010 {
  requirement MON-010-R1 (EARS) {
    text: "WHEN a shadow-trade result message is built THEN it SHALL start with [V2] and name the strategy, symbol, direction, prices and P&L"
    layers: [unit]
    scenarios: [result_message_shows_won_outcome_and_pnl, result_message_shows_lost_outcome]
  }
  requirement MON-010-R2 (EARS) {
    text: "WHEN an alert sound is chosen THEN it SHALL be distinct per alert kind and never one of v1's Funk, Glass, Hero or Ping"
    layers: [unit]
    scenarios: [no_sound_here_overlaps_v1s_set, every_alert_kind_maps_to_a_distinct_primary_sound]
  }
  scenario result_message_shows_won_outcome_and_pnl {
    given: "a Won trade"
    when: "the result message is built"
    then: "it shows the outcome and P&L"
    # delegates: telegram::tests::result_message_shows_won_outcome_and_pnl
  }
  scenario result_message_shows_lost_outcome {
    given: "a Lost trade"
    when: "the result message is built"
    then: "it shows the Lost outcome"
    # delegates: telegram::tests::result_message_shows_lost_outcome
  }
  scenario no_sound_here_overlaps_v1s_set {
    given: "every v2 AlertKind"
    when: "sounds_for runs"
    then: "no path ends in Funk, Glass, Hero or Ping .aiff"
    # delegates: sound::tests::no_sound_here_overlaps_v1s_set
  }
  scenario every_alert_kind_maps_to_a_distinct_primary_sound {
    given: "every AlertKind"
    when: "sounds_for runs"
    then: "each kind's primary sound differs"
    # delegates: sound::tests::every_alert_kind_maps_to_a_distinct_primary_sound
  }
}

decision MON-011 "Manual-trading alert: one Telegram message when price leaves the value area of a normally shaped developing profile and at least 2 of structure, order flow and the other timeframe agree with the fade back toward its POC" {
  status: accepted
  context: "User request 2026-10-07, for manual trading (not a shadow strategy, places nothing). The profile is the CURRENT session's developing volume profile (RTH from 08:30 CT, Globex from 17:00 CT). It must be a normal shape: D (bell), P or b; irregular profiles (double distribution, thin/elongated) never alert. Price above VAH means fade SHORT, below VAL fade LONG. Factors, each checked against the fade direction: structure (5-min bars of the session, pivot_n 3), order flow (session cumulative delta, directional at |delta| >= 500, the confirmation gate), and the other timeframe for that session type (bilore-core participant_view over the prior 1, 5 and 20 sessions' composite of the same type, RTH or Globex). Alert when at least 2 of the 3 agree (user: '2 or 3 align'). At most one alert per profile period (30 min RTH, 60 min Globex) unless price has crossed the POC since the last alert. The message shows the alignment and a text profile with VAH/POC/VAL and the price (user chose text over an image). Shape thresholds (first-pass, measured 2026-10-07): classify only after 2 completed periods; double distribution = on the profile smoothed over 5 points, a second local peak of at least 40% of the main one, at least 20% of the range away, with a valley of at most half that peak between them (raw 1-point buckets were too jagged and called a normal 10-06 irregular all day); elongated = value area wider than 65% of the range (a flat profile's value area spans ~70% of it, a bell's ~40%); D/P/b by the POC's third of the range. On 16 RTH sessions about 35% of hourly snapshots read double and 15% elongated. Replayed over 2026-09-30..10-07 (Globex and RTH) it would have sent 8 alerts, about one per session."
  consequences: "+ a high-quality, rate-limited prompt for the user's own fade trades. - the other-timeframe read leans WITH price outside composite value, so at the upper value area it often disagrees with a short fade: that is the data, not a bug. - the composites come from tpo_bars, whose pre-2026-10-02 RTH rows include post-close trades. - not blocked by SYS-006's volatility block (it is information, not an entry), but the message says when a block is on. - shape thresholds are untested on real profiles."
}

spec MON-011 {
  requirement MON-011-R1 (EARS) {
    text: "WHEN the monitor receives a live trade THEN it SHALL add it to the developing profile of its session, RTH 08:30-15:00 CT or Globex 17:00-08:30 CT, which restarts empty at each session start; trades between 15:00 and 17:00 CT belong to no session"
    layers: [unit]
    scenarios: [session_of_maps_rth_globex_and_the_gap, the_profile_restarts_at_each_session_start]
  }
  requirement MON-011-R2 (EARS) {
    text: "WHEN the profile has at least 2 completed periods THEN it SHALL be classified D, P or b by its POC's third of the range, or Irregular when it has a double distribution or a value area wider than 65% of its range; before that it SHALL not be classified"
    layers: [unit]
    scenarios: [a_bell_shaped_profile_is_d, a_profile_with_its_poc_in_the_upper_third_is_p, a_profile_with_its_poc_in_the_lower_third_is_b, a_double_distribution_is_irregular, a_thin_elongated_profile_is_irregular, too_early_in_the_session_is_not_classified]
  }
  requirement MON-011-R3 (EARS) {
    text: "WHEN price is above VAH or below VAL of a D, P or b profile THEN the fade direction SHALL be SHORT or LONG respectively; inside the value area or on an irregular profile there SHALL be no alert"
    layers: [unit]
    scenarios: [price_above_vah_fades_short, price_below_val_fades_long, price_inside_the_value_area_never_alerts, an_irregular_profile_never_alerts]
  }
  requirement MON-011-R4 (EARS) {
    text: "WHEN price is outside the value area of a D, P or b profile THEN va_alert::candidate SHALL carry each factor's read (structure, order flow, other timeframe) and their agreeing count without filtering on them; which candidates alert is MON-022"
    layers: [unit]
    scenarios: [a_candidate_carries_every_read_even_below_two_of_three]
  }
  requirement MON-011-R5 (EARS) {
    text: "WHEN an alert was sent in the current profile period THEN no other SHALL be sent in that period unless price has crossed the POC since; a new period SHALL allow a new alert"
    layers: [unit]
    scenarios: [one_alert_per_period, a_poc_cross_re_arms_within_the_period, a_new_period_re_arms]
  }
  requirement MON-011-R6 (EARS) {
    text: "WHEN the alert is sent THEN the message SHALL include a text profile of at most 24 rows marking VAH, POC, VAL and the price (the rest of the message is MON-022-R3)"
    layers: [unit]
    scenarios: [the_text_profile_marks_vah_poc_val_and_price, the_text_profile_fits_in_24_rows]
  }
  scenario a_candidate_carries_every_read_even_below_two_of_three {
    given: "a bell profile, price above VAH, structure agreeing with the short fade, order flow and the other timeframe against"
    when: "va_alert::candidate runs at that price and inside the value area"
    then: "a candidate fading SHORT with reads agree/against/against and 1 agreeing; none inside the value area"
    # delegates: va_alert::tests::a_candidate_carries_every_read_even_below_two_of_three
  }
  scenario session_of_maps_rth_globex_and_the_gap {
    given: "Monday 08:30, 14:59, 15:00, 16:59, 17:00 and Tuesday 02:00 CT, and Saturday noon"
    when: "va_alert::session_of runs"
    then: "RTH, RTH, none, none, Globex (Monday 17:00), the same Globex session, none"
    # delegates: va_alert::tests::session_of_maps_rth_globex_and_the_gap
  }
  scenario the_profile_restarts_at_each_session_start {
    given: "RTH trades on Monday, then a Globex trade at 17:00"
    when: "the developing profile is read after the Globex trade"
    then: "it holds only the Globex trade"
    # delegates: va_alert::tests::the_profile_restarts_at_each_session_start
  }
  scenario a_bell_shaped_profile_is_d {
    given: "a symmetric profile with its POC mid-range"
    when: "classify_shape runs"
    then: "D"
    # delegates: va_alert::tests::a_bell_shaped_profile_is_d
  }
  scenario a_profile_with_its_poc_in_the_upper_third_is_p {
    given: "volume concentrated near the top with a thin lower tail"
    when: "classify_shape runs"
    then: "P"
    # delegates: va_alert::tests::a_profile_with_its_poc_in_the_upper_third_is_p
  }
  scenario a_profile_with_its_poc_in_the_lower_third_is_b {
    given: "volume concentrated near the bottom with a thin upper tail"
    when: "classify_shape runs"
    then: "b"
    # delegates: va_alert::tests::a_profile_with_its_poc_in_the_lower_third_is_b
  }
  scenario a_double_distribution_is_irregular {
    given: "a tall bell and a separate lower hump with a thin valley between them (value area only 50% of the range)"
    when: "classify_shape runs"
    then: "Irregular"
    # delegates: va_alert::tests::a_double_distribution_is_irregular
  }
  scenario a_thin_elongated_profile_is_irregular {
    given: "volume spread evenly over the range (value area > 65% of it)"
    when: "classify_shape runs"
    then: "Irregular"
    # delegates: va_alert::tests::a_thin_elongated_profile_is_irregular
  }
  scenario too_early_in_the_session_is_not_classified {
    given: "a bell-shaped profile with only 1 completed period"
    when: "the alert is evaluated"
    then: "no shape and no alert"
    # delegates: va_alert::tests::too_early_in_the_session_is_not_classified
  }
  scenario price_above_vah_fades_short {
    given: "a D profile and price above VAH with 2 factors agreeing SHORT"
    when: "evaluate runs"
    then: "an Upper alert fading SHORT"
    # delegates: va_alert::tests::price_above_vah_fades_short
  }
  scenario price_below_val_fades_long {
    given: "a D profile and price below VAL with 2 factors agreeing LONG"
    when: "evaluate runs"
    then: "a Lower alert fading LONG"
    # delegates: va_alert::tests::price_below_val_fades_long
  }
  scenario price_inside_the_value_area_never_alerts {
    given: "a D profile, price between VAL and VAH, all factors agreeing"
    when: "evaluate runs"
    then: "no alert"
    # delegates: va_alert::tests::price_inside_the_value_area_never_alerts
  }
  scenario an_irregular_profile_never_alerts {
    given: "a double distribution with price above VAH and all factors agreeing"
    when: "evaluate runs"
    then: "no alert"
    # delegates: va_alert::tests::an_irregular_profile_never_alerts
  }
  scenario one_alert_per_period {
    given: "an alert sent in RTH period C"
    when: "the conditions hold again later in period C without a POC cross"
    then: "nothing is sent"
    # delegates: va_alert::tests::one_alert_per_period
  }
  scenario a_poc_cross_re_arms_within_the_period {
    given: "an alert sent above VAH in period C, then price trades through the POC"
    when: "price goes back above VAH in period C with the conditions met"
    then: "a second alert is sent"
    # delegates: va_alert::tests::a_poc_cross_re_arms_within_the_period
  }
  scenario a_new_period_re_arms {
    given: "an alert sent in period C"
    when: "the conditions hold in period D"
    then: "a new alert is sent"
    # delegates: va_alert::tests::a_new_period_re_arms
  }
  scenario the_text_profile_marks_vah_poc_val_and_price {
    given: "a profile with VAH, POC, VAL and price on different rows"
    when: "render_profile runs"
    then: "the rows carry VAH, POC, VAL markers and the price arrow, highest price first"
    # delegates: va_alert::tests::the_text_profile_marks_vah_poc_val_and_price
  }
  scenario the_text_profile_fits_in_24_rows {
    given: "a 60-point range at 0.25 ticks (240 levels)"
    when: "render_profile runs"
    then: "it uses at most 24 rows"
    # delegates: va_alert::tests::the_text_profile_fits_in_24_rows
  }
}

decision MON-012 "Telegram carries only won/lost shadow-trade results, the value-area alert, the daily summary and market-data outage alerts" {
  status: accepted
  context: "User, 2026-10-07: remove the useless Telegram alerts. Setup, invalidated and expired messages, the volatility block notices (SYS-006, now logged only) are no longer sent. The daily summary (MON-008) was switched off too and turned back on 2026-10-08 at the user's request. v1 sends nothing (bilore-ml BML-006); only the value-area alert has a sound (MON-013)."
  consequences: "+ a quiet chat where every message is a finished trade or a manual-trading prompt. - pending setups and volatility blocks are visible only in the logs and the cockpit. + one end-of-day scoreboard per weekday."
}

spec MON-012 {
  requirement MON-012-R1 (EARS) {
    text: "WHEN a shadow trade ends THEN its result SHALL go to Telegram only if it is Won or Lost"
    layers: [unit]
    scenarios: [only_won_and_lost_results_go_to_telegram]
  }
  scenario only_won_and_lost_results_go_to_telegram {
    given: "trades ending Won, Lost, Expired, Invalidated and Skipped"
    when: "result_goes_to_telegram runs for each"
    then: "true for Won and Lost only"
    # delegates: --bin bilore-monitor tests::only_won_and_lost_results_go_to_telegram
  }
}

decision MON-013 "The monitor's only sound is the value-area alert's" {
  status: accepted
  context: "User, 2026-10-07: keep sounds only for the value-area alert (MON-011); every other v2 sound (setup, won, lost, expired, invalidated) is silent. The cockpit's manual price alert keeps its own sound (Blow/Submarine). The value-area alert plays Sosumi (Pop fallback), which no longer marks setups; setups move to Pop, so every kind keeps a distinct primary and none overlap v1's (Funk, Glass, Hero, Ping) or the cockpit's."
  consequences: "+ a sound from the monitor always means a value-area alert. - won/lost results are now only on Telegram."
}

spec MON-013 {
  requirement MON-013-R1 (EARS) {
    text: "WHEN the monitor would play a sound THEN it SHALL play only for the value-area alert"
    layers: [unit]
    scenarios: [only_the_value_area_alert_makes_a_sound]
  }
  requirement MON-013-R2 (EARS) {
    text: "WHEN the value-area sound is chosen THEN it SHALL differ from v1's sounds and the cockpit's price-alert sounds"
    layers: [unit]
    scenarios: [the_value_area_sound_is_distinct_from_v1_and_the_cockpit]
  }
  scenario only_the_value_area_alert_makes_a_sound {
    given: "every AlertKind"
    when: "sound::enabled runs for each"
    then: "true for ValueArea only"
    # delegates: sound::tests::only_the_value_area_alert_makes_a_sound
  }
  scenario the_value_area_sound_is_distinct_from_v1_and_the_cockpit {
    given: "the ValueArea sounds"
    when: "they are compared with Funk, Glass, Hero, Ping, Blow and Submarine"
    then: "none match"
    # delegates: sound::tests::the_value_area_sound_is_distinct_from_v1_and_the_cockpit
  }
}

decision MON-014 "Only active strategies open trades: ml-model, fade-poc, fade-poc-fill and fade-roll-rth are deprecated, and fade-poc-wide (80-tick stop, 2R) replaces fade-poc-fill" {
  status: accepted
  context: "User decision 2026-10-12, after re-running the backtests (bilore-ml-rs, IBKR 5-min bars 2025-09-11..2026-09-30 and 105 tick days) and reviewing the shadow scoreboard: ml-model's direction is no better than random (20.0% vs 17.4% on tick-verified fills); fade-poc assumes fills (3 of 5 shadow wins never traded at the entry); today's fade rule with the live ~16-tick stop loses on ticks (-$559) and bars (-$9,604); fade-roll-rth loses at every window length. The registry (bilore-project-conf contracts/strategies.md) marks them deprecated and bilore_core::strategy::ACTIVE lists what still trades: fade-poc-wide, fade-poc-globex, fade-roll-evening (kept for more resolutions) and fade-roll-overnight. fade-poc-wide keeps fade-poc-fill's entries (prior RTH POC, trade_setup entry, fill required, RTH, no model gate) with the stop/target sweep's best geometry for that rule: 80 ticks, 2R (286 trades, 31.9%, +2.1 ticks/trade, +$736 over a year; H1 +$1,510, H2 -$774)."
  consequences: "+ the scoreboard stops growing for strategies with no evidence of an edge. + fade-poc-wide starts its own clean record. - fade-poc-wide is a forward test: its backtest edge is small and lost money in the second half. - an 80-tick stop is $100 per MES. - the cockpit's RTH Model and Risk/Setup panels stop updating (they showed the deprecated strategies' live reads). - deprecated trades still open after a restart are managed to their end."
}

spec MON-014 {
  requirement MON-014-R1 (EARS) {
    text: "WHEN the monitor would create a setup for a strategy THEN it SHALL do so only if bilore_core::strategy::is_active is true for it"
    layers: [unit]
    scenarios: [deprecated_strategies_are_not_active_for_the_monitor]
  }
  requirement MON-014-R2 (EARS) {
    text: "WHEN fade-poc-wide arms a setup THEN it SHALL fade toward the prior RTH POC with trade_setup's entry, an 80-tick stop and a 2R target, and SHALL not re-take a level stopped out that day in the same direction"
    layers: [unit]
    scenarios: [above_the_prior_poc_it_sells_with_an_80_tick_stop_and_2r_target, below_the_prior_poc_it_buys_with_an_80_tick_stop, a_level_stopped_out_today_is_not_retaken]
  }
  requirement MON-014-R3 (EARS) {
    text: "WHEN the daily summary is built THEN it SHALL list exactly the active strategies"
    layers: [unit]
    scenarios: [the_daily_summary_lists_the_active_strategies]
  }
  scenario deprecated_strategies_are_not_active_for_the_monitor {
    given: "the deprecated slugs"
    when: "the monitor asks strategy::is_active"
    then: "false"
    # delegates: strategy::tests::deprecated_strategies_are_not_active (bilore-core, run via -p bilore-core)
  }
  scenario above_the_prior_poc_it_sells_with_an_80_tick_stop_and_2r_target {
    given: "prior RTH POC 7732.50, VAH 7745.00, VAL 7722.75 and price 7740"
    when: "wide::wide_setup runs"
    then: "Short at trade_setup's VAH entry, stop 20 points above the entry, target 40 points below"
    # delegates: wide::tests::above_the_prior_poc_it_sells_with_an_80_tick_stop_and_2r_target
  }
  scenario below_the_prior_poc_it_buys_with_an_80_tick_stop {
    given: "the same profile and price 7728"
    when: "wide_setup runs"
    then: "Long, stop 20 points below the entry, target 40 points above"
    # delegates: wide::tests::below_the_prior_poc_it_buys_with_an_80_tick_stop
  }
  scenario a_level_stopped_out_today_is_not_retaken {
    given: "a Short at that entry stopped out earlier today"
    when: "wide_setup runs at 7740 again"
    then: "no setup, naming the stopped level"
    # delegates: wide::tests::a_level_stopped_out_today_is_not_retaken
  }
  scenario the_daily_summary_lists_the_active_strategies {
    given: "the registry"
    when: "the summary's strategy list is read"
    then: "it equals bilore_core::strategy::ACTIVE"
    # delegates: --bin bilore-monitor tests::the_daily_summary_lists_the_active_strategies
  }
}

decision MON-015 "When no MES trade arrives for 10 minutes while the market is open, Telegram says so once, and again when data is back" {
  status: accepted
  context: "User, 2026-10-17: if the IB Gateway login is waiting for phone approval, tell me on Telegram. Measured the same day on MES ticks since 2026-09-30: a real quiet market almost never goes 10 minutes without a trade (RTH never), but the feed dropped repeatedly for ~16 minutes (64 silences of 15-30 min, during RTH too) and for whole nights (09-29 5.6 h, 10-07 5.8 h, 10-08 6.9 h, 10-11 11 h, 10-15 7.3 h). The monitor reads tick_trades, so a silence there covers every cause: gateway waiting for 2FA, gateway down, recorder dead. Market open = CME equity futures: closed 16:00-17:00 CT daily and from Friday 16:00 to Sunday 17:00 CT; silence after a reopen counts from 17:00."
  consequences: "+ an outage is known within 10 minutes instead of the next morning. - until the ~16-minute drops are fixed, expect real alerts several times a day. - the alert cannot tell the causes apart; the message lists what to check."
}

spec MON-015 {
  requirement MON-015-R1 (EARS) {
    text: "WHEN the market is open and no trade has been recorded for 10 minutes, counting from the later of the last trade and the last 17:00 CT reopen THEN the monitor SHALL send one outage message, and SHALL send one all-clear when trades resume"
    layers: [unit]
    scenarios: [ten_minutes_of_silence_while_open_alerts_once, quiet_under_ten_minutes_sends_nothing, data_back_sends_one_all_clear, the_reopen_gets_a_grace_period]
  }
  requirement MON-015-R2 (EARS) {
    text: "WHEN the market is closed (16:00-17:00 CT daily, Friday 16:00 to Sunday 17:00 CT) THEN no outage SHALL be reported"
    layers: [unit]
    scenarios: [market_hours_follow_cme_equity_futures, silence_while_closed_never_alerts]
  }
  requirement MON-015-R3 (EARS) {
    text: "WHEN an outage or all-clear message is built THEN it SHALL name the symbol, since when (CT) and for how long, and list what to check"
    layers: [unit]
    scenarios: [feed_messages_say_since_when_and_what_to_check]
  }
  scenario market_hours_follow_cme_equity_futures {
    given: "Tue 10:00, Tue 16:30, Tue 17:00, Fri 16:30, Sat 12:00, Sun 16:59 and Sun 17:00 CT"
    when: "feed_watch::market_open runs"
    then: "open, closed, open, closed, closed, closed, open"
    # delegates: feed_watch::tests::market_hours_follow_cme_equity_futures
  }
  scenario ten_minutes_of_silence_while_open_alerts_once {
    given: "last trade Tuesday 10:00 CT"
    when: "checked at 10:09:59, 10:10, 10:11 and 10:20"
    then: "nothing, then one Down since 10:00, then nothing more"
    # delegates: feed_watch::tests::ten_minutes_of_silence_while_open_alerts_once
  }
  scenario quiet_under_ten_minutes_sends_nothing {
    given: "trades every 9 minutes"
    when: "checked each minute"
    then: "no notice"
    # delegates: feed_watch::tests::quiet_under_ten_minutes_sends_nothing
  }
  scenario data_back_sends_one_all_clear {
    given: "an outage since 10:00 CT"
    when: "a trade arrives at 10:25 and the watch is checked twice"
    then: "one Back after 25 minutes, then nothing"
    # delegates: feed_watch::tests::data_back_sends_one_all_clear
  }
  scenario the_reopen_gets_a_grace_period {
    given: "last trade Friday 15:59 CT"
    when: "checked Sunday 17:05 and 17:10 CT"
    then: "nothing, then Down since Sunday 17:00"
    # delegates: feed_watch::tests::the_reopen_gets_a_grace_period
  }
  scenario silence_while_closed_never_alerts {
    given: "last trade Friday 15:59 CT"
    when: "checked Saturday noon and Sunday 16:59 CT"
    then: "nothing"
    # delegates: feed_watch::tests::silence_while_closed_never_alerts
  }
  scenario feed_messages_say_since_when_and_what_to_check {
    given: "an outage on MESZ6 since 23:06 CT, 12 minutes long, and its end after 346 minutes"
    when: "feed_down_message and feed_back_message run"
    then: "'NO MARKET DATA — MESZ6', 'since 23:06 CT', '12 min', IB Gateway approval; then 'MARKET DATA BACK — MESZ6' after 346 min"
    # delegates: telegram::tests::feed_messages_say_since_when_and_what_to_check
  }
}

decision MON-016 "fade-priorpoc-2r: today's prior-RTH-POC fade with a 60% value area, a 40-tick stop and a 2R target, RTH only, closed at 15:00 — the first 2026-10-17 sweep strategy in shadow" {
  status: accepted
  context: "User decision 2026-10-18: put the 2026-10-17 tick sweep's winners in shadow, starting with the registry's lowest-risk one. bilore-ml-rs backtest_profile_sweep (docs/findings/2026-10-17-profile-sweep.md), variant A over 109 fully recorded RTH sessions, fill required, 2 ticks cost: 116 trades, 40.6% won, +$1,005, max drawdown -$420, H1 +$283, H2 +$723. The rule is fade-poc-wide's (fade toward the prior RTH POC, trade_setup's entry, no re-take of a stopped level, flip invalidation) with two differences taken from the sweep: the prior session's value area covers 60% of its volume instead of 70%, so entries sit closer to the POC, and the stop is 40 ticks with a 2R target. Like the sweep, prior levels come only from a fully recorded RTH session's ticks (no session_profiles fallback, which is 70%), and the trade ends at 15:00 CT: a pending setup expires, an open position is closed at the last RTH price."
  consequences: "+ the live rule is the backtested rule, so the shadow record measures the backtest's edge. + the smallest drawdown of the six winners; a stop costs $50 per MES. - in-sample: picked from 1,200 combinations on the same sessions. - live keeps SYS-006 (no new setups 08:30-09:00 or around US releases, spikes), which the sweep didn't have. - a day after an incompletely recorded RTH session has no setups."
}

spec MON-016 {
  requirement MON-016-R1 (EARS) {
    text: "WHEN the prior RTH session is fully recorded THEN fade-priorpoc-2r's levels SHALL be its tick volume profile's POC and 60% value area; otherwise there SHALL be no levels"
    layers: [unit]
    scenarios: [a_60_percent_value_area_is_cut_from_the_same_ticks, a_partly_recorded_session_gives_no_60_percent_levels]
  }
  requirement MON-016-R2 (EARS) {
    text: "WHEN fade-priorpoc-2r arms a setup THEN it SHALL fade toward the prior RTH POC with trade_setup's entry, a 40-tick stop and a 2R target, and SHALL not re-take a level stopped out that day in the same direction"
    layers: [unit]
    scenarios: [above_the_prior_poc_it_sells_with_a_40_tick_stop_and_2r_target, below_the_prior_poc_it_buys_with_a_40_tick_stop, a_stopped_level_is_not_retaken_by_priorpoc]
  }
  requirement MON-016-R3 (EARS) {
    text: "WHILE outside 08:30-15:00 CT THEN fade-priorpoc-2r SHALL arm nothing, and at 15:00 its open trade SHALL end: a pending setup expires, an entered one is closed at the last RTH price"
    layers: [unit]
    scenarios: [it_trades_only_from_08_30_to_15_00, at_15_00_an_entered_trade_closes_at_the_last_rth_price, at_15_00_a_pending_setup_expires]
  }
  requirement MON-016-R4 (EARS) {
    text: "WHEN fade-priorpoc-2r stores a setup THEN its confidence SHALL be the registry's entry trust: 0.5 + 0.5 x clamp01(|price - prior POC| / stop distance)"
    layers: [unit]
    scenarios: [priorpoc_trust_is_the_extension_beyond_the_prior_poc_over_its_40_tick_stop]
  }
  scenario priorpoc_trust_is_the_extension_beyond_the_prior_poc_over_its_40_tick_stop {
    given: "price 7740 with prior POC 7732.50 and the Short setup's 10-point stop"
    when: "priorpoc::trust runs"
    then: "0.875 (7.5 of 10 points extended)"
    # delegates: priorpoc::tests::priorpoc_trust_is_the_extension_beyond_the_prior_poc_over_its_40_tick_stop
  }
  scenario a_60_percent_value_area_is_cut_from_the_same_ticks {
    given: "a fully recorded session whose 70% value area is 100.00-100.50"
    when: "levels::rth_levels_from_ticks_pct runs with 60"
    then: "same POC 100.25, value area 100.00-100.25"
    # delegates: levels::tests::a_60_percent_value_area_is_cut_from_the_same_ticks
  }
  scenario a_partly_recorded_session_gives_no_60_percent_levels {
    given: "a recording that starts at 09:10"
    when: "rth_levels_from_ticks_pct runs with 60"
    then: "no levels"
    # delegates: levels::tests::a_partly_recorded_session_gives_no_60_percent_levels
  }
  scenario above_the_prior_poc_it_sells_with_a_40_tick_stop_and_2r_target {
    given: "prior RTH POC 7732.50, VAH 7745.00, VAL 7722.75 and price 7740"
    when: "priorpoc::setup runs"
    then: "Short at trade_setup's VAH entry 7746.50, stop 10 points above, target 20 points below"
    # delegates: priorpoc::tests::above_the_prior_poc_it_sells_with_a_40_tick_stop_and_2r_target
  }
  scenario below_the_prior_poc_it_buys_with_a_40_tick_stop {
    given: "the same profile and price 7728"
    when: "priorpoc::setup runs"
    then: "Long at 7721.25, stop 10 points below, target 20 points above"
    # delegates: priorpoc::tests::below_the_prior_poc_it_buys_with_a_40_tick_stop
  }
  scenario a_stopped_level_is_not_retaken_by_priorpoc {
    given: "a Short at 7746.50 stopped out earlier today"
    when: "priorpoc::setup runs at 7740 again"
    then: "no setup, naming the stopped level"
    # delegates: priorpoc::tests::a_stopped_level_is_not_retaken_by_priorpoc
  }
  scenario it_trades_only_from_08_30_to_15_00 {
    given: "Chicago times 08:29:59, 08:30, 14:59:59, 15:00, 20:00"
    when: "priorpoc::in_rth runs"
    then: "false, true, true, false, false"
    # delegates: priorpoc::tests::it_trades_only_from_08_30_to_15_00
  }
  scenario at_15_00_an_entered_trade_closes_at_the_last_rth_price {
    given: "an entered Short from 7746.50 and a last RTH price of 7740.00"
    when: "priorpoc::close_at_rth_end runs"
    then: "Expired, exit 7740.00, +26 ticks"
    # delegates: priorpoc::tests::at_15_00_an_entered_trade_closes_at_the_last_rth_price
  }
  scenario at_15_00_a_pending_setup_expires {
    given: "a pending Long"
    when: "priorpoc::close_at_rth_end runs"
    then: "Expired with no exit price"
    # delegates: priorpoc::tests::at_15_00_a_pending_setup_expires
  }
}

decision MON-017 "The other five 2026-10-17 sweep winners run in shadow, each in its own slot, on bilore-ml-rs's shared sweep engine" {
  status: accepted
  context: "User, 2026-10-18: build all the remaining sweep strategies, each in shadow independently, to learn as fast as possible which ones are valid and graduate. Each is a profile_fade config on poc_anchor's TodayTracker + arm (ML-007), the code the sweep itself now runs; the re-run on that code reproduced every published number (bilore-ml-rs docs/findings/2026-10-17-profile-sweep.md). fade-devpoc-sw: C stable, VA 60, 120t, 1R, no re-take (167t, +$2,721). fade-devpoc-anchor-2r: E+C, VA 60, 40t, 2R, re-take allowed (441t, +$2,735). fade-devpoc-live-va: E+C, VA 70, 120t, 0.75R, re-take allowed (252t, +$2,048). fade-devpoc-0930: C 09:30, VA 60, 120t, 1R, no re-take (175t, +$996). fade-todaylvl-0.75r: E, VA 60, 60t, 0.75R, re-take allowed (361t, +$834). The three re-take rules are deliberate exceptions to the 2026-09-30 no-re-take rule: their evidence is the re-take version. Like the sweep: prior levels only from a fully recorded RTH session's ticks, overnight high/low from that session's 15:00 to 08:30, RTH only, closed at 15:00."
  consequences: "+ five independent records start together; each graduates or is retired on its own. + live = backtest by construction. - all five are in-sample winners of a 1,200-combo search, so some will fail. - three re-take a level that just stopped them out. - 120-tick stops cost $150 per MES. - live keeps SYS-006 blocks the sweep didn't have."
}

spec MON-017 {
  requirement MON-017-R1 (EARS) {
    text: "WHEN the monitor starts THEN profile_fade SHALL run exactly the five sweep rules with their variant, value-area percent, stop, target and re-take setting"
    layers: [unit]
    scenarios: [the_five_profile_fades_are_the_sweep_winners]
  }
  requirement MON-017-R2 (EARS) {
    text: "WHEN a profile fade arms THEN it SHALL fade the variant's active POC with poc_anchor::arm over the live TodayTracker's today and clear state"
    layers: [unit]
    scenarios: [a_stable_poc_fade_leans_on_the_prior_poc_until_clear_then_the_developing_one, todays_levels_add_entry_anchors]
  }
  requirement MON-017-R3 (EARS) {
    text: "WHEN a profile fade stores a setup THEN its confidence SHALL be 0.5 + 0.5 x clamp01(distance / stop distance), the distance measured to the faded POC (devpoc-sw, devpoc-live-va, devpoc-0930) or to the nearest of today's levels (devpoc-anchor-2r, todaylvl-0.75r)"
    layers: [unit]
    scenarios: [profile_fade_trust_follows_the_registry]
  }
  scenario the_five_profile_fades_are_the_sweep_winners {
    given: "profile_fade::configs"
    when: "it is read"
    then: "devpoc-sw C-stable 60 120t 1R no-retake; devpoc-anchor-2r E+C 60 40t 2R retake; devpoc-live-va E+C 70 120t 0.75R retake; devpoc-0930 C-time 60 120t 1R no-retake; todaylvl-0.75r E 60 60t 0.75R retake"
    # delegates: profile_fade::tests::the_five_profile_fades_are_the_sweep_winners
  }
  scenario a_stable_poc_fade_leans_on_the_prior_poc_until_clear_then_the_developing_one {
    given: "prior POC 7732.50, developing POC 7770, price 7750"
    when: "fade-devpoc-sw arms before and after the stable trigger"
    then: "Short against the prior POC before; Long toward the developing POC after"
    # delegates: profile_fade::tests::a_stable_poc_fade_leans_on_the_prior_poc_until_clear_then_the_developing_one
  }
  scenario todays_levels_add_entry_anchors {
    given: "today's IB low 7748 below price 7750 with the prior POC above"
    when: "fade-todaylvl-0.75r arms"
    then: "the anchor may be one of today's levels"
    # delegates: profile_fade::tests::todays_levels_add_entry_anchors
  }
  scenario profile_fade_trust_follows_the_registry {
    given: "price 7766, faded developing POC 7770, nearest of today's levels IB high 7768, a 10-point stop"
    when: "trust runs for a POC rule and a today-levels rule"
    then: "0.7 and 0.6"
    # delegates: profile_fade::tests::profile_fade_trust_follows_the_registry
  }
}

decision MON-018 "Prior RTH levels from ticks need a complete session: ticks in at least 380 of the 390 minutes (ML-008)" {
  status: accepted
  context: "User, 2026-10-18 (yes to tightening the live check). levels::rth_levels_from_ticks only checked the first and last tick, so a day full of recorder drop-outs (2026-10-16: 16 holes, 123 minutes) would give the next day's strategies levels built from a partial profile. It now uses bilore-ml-rs poc_anchor::fully_recorded, the rule the profile sweep uses, so live and backtest pick sessions the same way. fade-priorpoc-2r and the profile fades then arm nothing that day; fade-poc-wide keeps its session_profiles fallback (MON-014)."
  consequences: "+ no strategy trades on levels from a broken recording. - each recorder drop-out day costs the tick-level strategies the next day."
}

spec MON-018 {
  requirement MON-018-R1 (EARS) {
    text: "WHEN the prior RTH levels are built from recorded ticks THEN there SHALL be none unless poc_anchor::fully_recorded holds for that session's first tick, last tick and minutes with ticks"
    layers: [unit]
    scenarios: [a_session_with_recording_holes_gives_no_levels, a_complete_session_gives_levels]
  }
  scenario a_session_with_recording_holes_gives_no_levels {
    given: "ticks from 08:30 to 14:59 but only 267 minutes with ticks (10-16's shape)"
    when: "rth_levels_from_ticks_pct runs"
    then: "no levels"
    # delegates: levels::tests::a_session_with_recording_holes_gives_no_levels
  }
  scenario a_complete_session_gives_levels {
    given: "ticks from 08:30 to 14:59 in 385 minutes"
    when: "rth_levels_from_ticks runs"
    then: "POC 100.25, value area 100.00-100.25"
    # delegates: levels::tests::a_fully_recorded_session_gives_its_poc_and_value_area
  }
}

decision MON-019 "fade-devpoc-anchor-2r and fade-todaylvl-0.75r leave shadow: both lose on complete sessions" {
  status: accepted
  context: "User decision 2026-10-18. Re-run on the 51 sessions recorded in at least 380 of 390 minutes (bilore-ml-rs findings 2026-10-17, 'Data-quality caveat'): fade-devpoc-anchor-2r 296 trades, -$118 (H1 -$384); fade-todaylvl-0.75r 201 trades, -$476, negative in both halves. Their published edge came from near-empty sessions. They are removed from bilore_core::strategy::ACTIVE, so profile_fade arms nothing for them (is_active); their configs and any rows stay."
  consequences: "+ shadow results concentrate on rules that survive clean data. - if the clean sample (51 sessions) is itself unrepresentative, two possibly-good rules lose their forward test."
}

spec MON-019 {
  requirement MON-019-R1 (EARS) {
    text: "WHEN the profile fades arm THEN fade-devpoc-anchor-2r and fade-todaylvl-0.75r SHALL not, because strategy::is_active is false for them"
    layers: [unit]
    scenarios: [retired_profile_fades_are_not_active]
  }
  scenario retired_profile_fades_are_not_active {
    given: "the deprecated slugs, including fade-devpoc-anchor-2r and fade-todaylvl-0.75r (2026-10-18)"
    when: "strategy::is_active runs for each"
    then: "false"
    # delegates: strategy::tests::deprecated_strategies_are_not_active (bilore-core)
  }
}

decision MON-020 "Shadow keeps only the prior-POC fades: fade-poc-wide and three devpoc fades retire, fade-priorpoc-va60-1r and fade-priorpoc-va80-1.5r join" {
  status: accepted
  context: "User decision 2026-10-18 after the full sweep on the 51 complete sessions (bilore-ml-rs docs/findings/2026-10-18-profile-sweep-complete.md). Robust all-fills combos cluster in variant A (today's prior-POC rule): 22/240, against 0-3 for the developing-POC variants. Retired: fade-poc-wide (40t, -$595, both halves negative), fade-devpoc-sw (+$1,751, H2 -$565), fade-devpoc-live-va (+$520, H2 -$429), fade-devpoc-0930 (+$1,064, H2 -$538). Added as profile_fade config rows (variant A, so the faded POC and the levels are the prior session's): fade-priorpoc-va60-1r, VA 60, 60t, 1R, re-take allowed (78t, +$545, H1 +$325 / H2 +$220); fade-priorpoc-va80-1.5r, VA 80, 40t, 1.5R, no re-take (73t, +$605, +$255 / +$350). The monitor builds the prior profile and today's tracker for every value-area percent a config uses (60, 70, 80), not a fixed 60/70."
  consequences: "+ shadow concentrates on the only region with many robust neighbours. + new prior-POC variants are a config row. - 51 sessions; some robust combos are luck. - three prior-POC rules with overlapping entries will often trade together."
}

spec MON-020 {
  requirement MON-020-R1 (EARS) {
    text: "WHEN the profile fades are configured THEN they SHALL include fade-priorpoc-va60-1r (A, VA 60, 60t, 1R, re-take) and fade-priorpoc-va80-1.5r (A, VA 80, 40t, 1.5R, no re-take), trust from the faded POC"
    layers: [unit]
    scenarios: [the_complete_session_picks_are_prior_poc_fades]
  }
  requirement MON-020-R2 (EARS) {
    text: "WHEN a variant-A profile fade arms THEN it SHALL fade the prior POC from the prior profile's levels whether or not today's POC is clear"
    layers: [unit]
    scenarios: [a_prior_poc_fade_ignores_the_developing_profile]
  }
  requirement MON-020-R3 (EARS) {
    text: "WHEN the monitor builds prior profiles and today's trackers THEN it SHALL build one for every value-area percent a configured fade uses"
    layers: [unit]
    scenarios: [every_configured_value_area_is_tracked]
  }
  requirement MON-020-R4 (EARS) {
    text: "WHEN a retired strategy would arm THEN it SHALL not, because strategy::is_active is false for fade-poc-wide, fade-devpoc-sw, fade-devpoc-live-va and fade-devpoc-0930"
    layers: [unit]
    scenarios: [the_retired_fades_are_not_active]
  }
  scenario the_complete_session_picks_are_prior_poc_fades {
    given: "profile_fade::configs"
    when: "the two 2026-10-18 picks are read"
    then: "variant A, VA 60 / 60t / 1R / re-take and VA 80 / 40t / 1.5R / no re-take, trust FadedPoc"
    # delegates: profile_fade::tests::the_complete_session_picks_are_prior_poc_fades
  }
  scenario a_prior_poc_fade_ignores_the_developing_profile {
    given: "prior POC 7732.50 and a clear developing POC 7770, price 7740"
    when: "fade-priorpoc-va60-1r arms"
    then: "Short against 7732.50 at a prior-profile level, 15-point stop, 15-point target"
    # delegates: profile_fade::tests::a_prior_poc_fade_ignores_the_developing_profile
  }
  scenario every_configured_value_area_is_tracked {
    given: "the configs"
    when: "profile_fade::va_pcts runs"
    then: "60, 70, 80"
    # delegates: profile_fade::tests::every_configured_value_area_is_tracked
  }
  scenario the_retired_fades_are_not_active {
    given: "the deprecated slugs"
    when: "strategy::is_active runs"
    then: "false"
    # delegates: strategy::tests::deprecated_strategies_are_not_active (bilore-core)
  }
}

decision MON-021 "When the monitor records a shadow trade for a strategy listed in [execution], it publishes the order intent if bilore-core's execution gate allows it (bilore-specs SYS-009-R1)" {
  status: accepted
  context: "User, 2026-10-18: build execution and put the recommended strategies on paper. The monitor is where the shadow trade is born, so it is where the order intent is decided: after each successful insert it reads bilore-ml/config/trading_rules.toml ([execution] mode/strategies/account_daily_loss_cap_usd, [daily_loss_cap], [platform.ib_tws] autotrade_enabled), the kill-switch flag file (~/.config/bilore/kill_switch, the cockpit toggles it), today's realized dollars per strategy from live_orders in that mode, the strategy's go-live gate (live mode only) and the volatility gate, and calls bilore_core::execution::may_execute. Allowed: OrderIntent::new_order is published on bilore.order.intent through JetStream (stream BILORE_ORDERS, created if missing) and logged; refused: one log line with the reason. The config is re-read on every decision, so editing it needs no restart. Follow-ups are not sent: the executor follows the shadow row's outcome in the database (SYS-009-R3). The strategy cap uses SYS-001's book with Mode::Live semantics in both modes; the book lives in memory, so a restart re-enables a capped strategy."
  consequences: "+ the order and the shadow trade are the same decision. + a config edit or the kill switch takes effect on the next trade. - a failed publish leaves that trade shadow-only (logged). - the in-memory strategy cap resets on restart."
}

spec MON-021 {
  requirement MON-021-R1 (EARS) {
    text: "WHEN the trading rules are read THEN the execution config SHALL be [execution] paper, live, autotrade and account_daily_loss_cap_usd (MON-023; v1's [platform.ib_tws] autotrade_enabled is not read), with the strategy caps from [daily_loss_cap]; a missing [execution] SHALL mean nothing executes"
    layers: [unit]
    scenarios: [execution_config_is_read_from_trading_rules, missing_execution_section_means_off]
  }
  requirement MON-021-R2 (EARS) {
    text: "WHEN a shadow trade is recorded for a listed strategy THEN the checks SHALL use that strategy's and the account's realized dollars today in the configured mode, the strategy cap from [daily_loss_cap], the kill-switch file, and the go-live gate only in live mode"
    layers: [unit]
    scenarios: [checks_use_todays_realized_dollars_and_the_caps]
  }
  scenario execution_config_is_read_from_trading_rules {
    given: "a trading_rules.toml with mode paper, two strategies, cap 100, autotrade false, MES cap 100"
    when: "exec::read_config runs"
    then: "Paper, the two slugs, Some(100), autotrade false, MES -> 100"
    # delegates: exec::tests::execution_config_is_read_from_trading_rules
  }
  scenario missing_execution_section_means_off {
    given: "a trading_rules.toml without [execution]"
    when: "exec::read_config runs"
    then: "mode Off, no strategies, no account cap"
    # delegates: exec::tests::missing_execution_section_means_off
  }
  scenario checks_use_todays_realized_dollars_and_the_caps {
    given: "realized today: va60 -100, va80 -20; MES cap 100"
    when: "exec::checks runs for va60 and for va80"
    then: "va60 refused by its own cap; va80 allowed by its own cap; account realized -120 for both"
    # delegates: exec::tests::checks_use_todays_realized_dollars_and_the_caps
  }
}

decision MON-022 "The value-area alert drops the structure and order-flow votes and the 2-of-3 count: it fires unless the other timeframe is against the fade, in RTH and Globex, and the message gives the POC target, an 8-point stop, the 30-minute range and net large prints" {
  status: accepted
  context: "User decision 2026-10-26, from the MON-011 study (bilore-ml-rs/docs/findings/2026-10-26-va-alert-factors.md; bin/backtest_va_alert replays the live code and matched 21 of 25 live alerts). 49 complete RTH + 8 Globex sessions, 534 setups, entry at the alert price, 2 ticks cost: the 2-of-3 alerts did no better than the setups they rejected (POC target, 6-pt stop: +0.23 vs -0.06 pt). Order flow agreeing with the fade was worse in every geometry, both halves and RTH alone (-0.9 to -1.2 pt/trade; 6/6 bootstrap CI -1.97..-0.03); structure had no consistent sign; the other timeframe against was worse (-0.8 to -1.2; 6/6 CI -2.19..-0.02). Other timeframe not against: 234 setups, 41 sessions, POC target with an 8-point stop 64% win, +1.05 pt (H1 +1.03, H2 +1.07); RTH 177, 58%, +0.43 (H1 +1.03, H2 -0.50); Globex 57 in 7 sessions, 79%, +2.97. An 8-point stop beat 4 and 6 with the POC as target in every subset. Quiet market (30-min range < 10) reached the POC 60% vs 47% but not fixed targets, and large prints net with the fade were a small plus: info lines, not filters. The user wants it in RTH too, to learn whether it works there."
  consequences: "+ the alert stops counting a factor that pointed the wrong way. + every alert carries a plan (target, stop). - about 5 setups per session pass instead of ~1.3 (the throttle still allows one per period unless the POC is crossed). - RTH evidence is weak and its recent half negative; re-run bin/backtest_va_alert as sessions accumulate. - the rule was chosen after looking at the data: a forward test."
}

spec MON-022 {
  requirement MON-022-R1 (EARS) {
    text: "WHEN a candidate's other timeframe is against the fade THEN no alert SHALL fire; otherwise it SHALL fire whatever structure and order flow read (neutral or unavailable other timeframe included)"
    layers: [unit]
    scenarios: [structure_and_order_flow_no_longer_decide, the_other_timeframe_against_vetoes_the_alert]
  }
  requirement MON-022-R2 (EARS) {
    text: "WHEN an alert is built THEN its stop SHALL be 8 points beyond the entry price, and the tape SHALL report the last 30 minutes' range (quiet under 10 points) and the session's large prints (50+ contracts) by aggressor side, restarting each session"
    layers: [unit]
    scenarios: [the_alert_carries_an_8_point_stop_beyond_the_entry, the_tape_reads_the_30_minute_range_and_net_large_prints, the_tape_restarts_with_the_session]
  }
  requirement MON-022-R3 (EARS) {
    text: "WHEN the alert is sent THEN the message SHALL show the side, fade direction, shape, session and period, the POC target with its distance, the stop, the other timeframe's read, quiet or active with the 30-minute range, net large prints with or against the fade, and VAH/POC/VAL, and SHALL not show structure, order flow or an alignment count"
    layers: [unit]
    scenarios: [va_alert_message_shows_the_trade_plan_and_profile]
  }
  scenario structure_and_order_flow_no_longer_decide {
    given: "price above VAH of a bell profile, structure bullish, delta +800, no other-timeframe lean"
    when: "va_alert::evaluate runs"
    then: "an alert: structure and order flow read against, the other timeframe neutral"
    # delegates: va_alert::tests::structure_and_order_flow_no_longer_decide
  }
  scenario the_other_timeframe_against_vetoes_the_alert {
    given: "price above VAH, structure bearish and delta -800 (both with the short fade), the other timeframe leaning Long; then only the other timeframe, leaning Short"
    when: "va_alert::evaluate runs"
    then: "no alert, then an alert"
    # delegates: va_alert::tests::the_other_timeframe_against_vetoes_the_alert
  }
  scenario the_alert_carries_an_8_point_stop_beyond_the_entry {
    given: "a short fade at 5009 and a long fade at 5002"
    when: "Alert::stop runs"
    then: "5017 and 4994"
    # delegates: va_alert::tests::the_alert_carries_an_8_point_stop_beyond_the_entry
  }
  scenario the_tape_reads_the_30_minute_range_and_net_large_prints {
    given: "a 60-lot buy 70 minutes earlier, a 50-lot sell, a 3-lot sell and an 80-lot buy within 30 minutes spanning 5001-5009"
    when: "Tape::context runs, then again after a trade at 5012"
    then: "range 8, 2 large buys and 1 large sell, quiet, net -1 for a short; then not quiet"
    # delegates: va_alert::tests::the_tape_reads_the_30_minute_range_and_net_large_prints
  }
  scenario the_tape_restarts_with_the_session {
    given: "an RTH large print at 14:50, then a Globex trade at 17:01"
    when: "Tape::context runs at 17:01"
    then: "range 0 and no large prints"
    # delegates: va_alert::tests::the_tape_restarts_with_the_session
  }
  scenario va_alert_message_shows_the_trade_plan_and_profile {
    given: "an Upper SHORT alert at 5009.25 on a P profile, POC 5005, a 7.5-point 30-minute range, 1 large buy and 3 large sells; then a 14-point range with 2 large buys"
    when: "telegram::va_alert_message runs"
    then: "target POC 5005.00 (4.25 pt), stop 5017.25 (8 pt), the other timeframe's read, quiet, large prints +2 with the fade, the profile block, and no structure, order flow or alignment; then active and -2 against the fade"
    # delegates: telegram::tests::va_alert_message_shows_the_trade_plan_and_profile
  }
}

decision MON-023 "Each strategy executes in its own mode: the monitor reads [execution] paper and live lists and [execution] autotrade, and publishes a strategy's intent on its mode's subject (bilore-specs SYS-014)" {
  status: accepted
  context: "User, 2026-10-26: fade-roll-overnight live on MES, the other strategies on paper (SYS-014, SYS-015). maybe_execute takes the mode from ExecConfig::mode_for(slug), reads that mode's realized dollars for the caps, checks the go-live gate only for live, and publishes on intent_subject(mode). The old single mode/strategies keys and a strategy in both lists are config errors: logged, nothing executes."
  consequences: "+ paper and live run side by side. - a config left in the old shape stops all execution until migrated (fail closed)."
}

spec MON-023 {
  requirement MON-023-R1 (EARS) {
    text: "WHEN the trading rules are read THEN [execution] paper and live SHALL give each strategy's mode, [execution] autotrade the live switch, and the old mode/strategies keys or a strategy in both lists SHALL be refused"
    layers: [unit]
    scenarios: [the_old_single_mode_and_a_strategy_in_both_lists_are_refused]
  }
  scenario the_old_single_mode_and_a_strategy_in_both_lists_are_refused {
    given: "[execution] mode = paper with strategies; then fade-roll-overnight in both paper and live"
    when: "exec::read_config runs"
    then: "an error naming SYS-014; then an error saying both paper and live"
    # delegates: exec::tests::the_old_single_mode_and_a_strategy_in_both_lists_are_refused
  }
}

decision MON-024 "fade-poc-globex leaves shadow: it loses in shadow and its backtest lost in the first half of the year" {
  status: accepted
  context: "User decision 2026-10-26. Shadow (bilore-backtest-gate 2026-10-26): 13 resolved, 4 won, 9 lost, 30.7%, -4.61 ticks/trade, -$75. Registered 2026-09-30 as a forward test whose backtest edge (+3.9..5.1 ticks/trade on 1-min bars) lost money in the first half of the year. It is removed from strategy::ACTIVE (bilore-core CORE-008), its arming now checks strategy::is_active (before, only the daily summary and the gate read ACTIVE), and it leaves the paper list. Rows are kept; an open trade still resolves."
  consequences: "+ Globex shadow results concentrate on the rolling fades and fade-va-alert. - 13 trades is a small sample; if it was bad luck, a possibly-good rule loses its forward test."
}

spec MON-024 {
  requirement MON-024-R1 (EARS) {
    text: "WHEN fade-poc-globex would arm THEN it SHALL not, because strategy::is_active is false for it"
    layers: [unit]
    scenarios: [fade_poc_globex_is_not_active]
  }
  scenario fade_poc_globex_is_not_active {
    given: "the deprecated slugs, including fade-poc-globex (2026-10-26)"
    when: "strategy::is_active runs for each"
    then: "false"
    # delegates: strategy::tests::deprecated_strategies_are_not_active (bilore-core)
  }
}

decision MON-025 "fade-va-alert: the value-area alert as a shadow trade — enter at the alert price toward the developing POC, 8-point stop, one open trade at a time, closed at the session end, RTH and Globex" {
  status: accepted
  context: "User decision 2026-10-26 ('build the new strategy'), from the MON-011/MON-022 study (bilore-ml-rs findings 2026-10-26-va-alert-factors; bin/backtest_va_alert replays the live code). Whenever the MON-022 alert is sent (same evaluate and throttle) and the slot is free and the volatility block (SYS-006) allows, the monitor records a trade: entered at once at the alert price (va_alert::Alert::shadow_trade), target = the POC at alert time, stop = Alert::stop (8 points beyond the entry), 1 MES, trust 0.5 + 0.5 x clamp01(|entry - POC| / 8). No re-take rule and no flip invalidation (the replay had none). When the trade's session ends (va_alert::session_over: 15:00 for RTH, 08:30 for Globex) it is closed at the last in-session price. Rows are stored under the session's trading date (va_alert::trading_date: RTH its own date, Globex the next day). Evidence, one trade at a time, 2 ticks cost, 49 RTH + 8 Globex complete sessions: 159 trades, 60% win, +0.98 pt/trade, +$776, max drawdown -$480, H1 +$472 / H2 +$304; RTH 125 trades +$294 (H2 -$179); Globex 34 trades +$482 in 7 sessions. It is not in [execution] (shadow only)."
  consequences: "+ the alert's RTH and Globex value is measured automatically, trade by trade, in the daily summary and the go-live gate. - chosen after looking at the data: a forward test. - the replay ignored the volatility block; live skips trades during one."
}

spec MON-025 {
  requirement MON-025-R1 (EARS) {
    text: "WHEN the value-area alert is sent and the fade-va-alert slot is free THEN a trade SHALL be recorded entered at the alert price in the fade direction, with the POC as target, the stop 8 points beyond the entry, 1 contract and trust 0.5 + 0.5 x clamp01(|entry - POC| / 8)"
    layers: [unit]
    scenarios: [the_alert_becomes_an_entered_trade_toward_the_poc, the_trust_measures_the_distance_to_the_poc_over_the_stop]
  }
  requirement MON-025-R2 (EARS) {
    text: "WHEN a fade-va-alert trade's session ends THEN it SHALL be closed at the last in-session price, and its row SHALL be dated by the session's trading date"
    layers: [unit]
    scenarios: [a_trade_ends_with_its_session, rows_are_dated_by_the_sessions_trading_date]
  }
  scenario the_alert_becomes_an_entered_trade_toward_the_poc {
    given: "a short alert at 5009.00 with POC 5005.00, and a long alert at 5002.00"
    when: "Alert::shadow_trade runs"
    then: "Short entered at 5009.00, stop 5017.00, target 5005.00, 1 contract; Long entered at 5002.00, stop 4994.00, target 5005.00"
    # delegates: va_alert::tests::the_alert_becomes_an_entered_trade_toward_the_poc
  }
  scenario the_trust_measures_the_distance_to_the_poc_over_the_stop {
    given: "alerts 4 points and 12 points from the POC"
    when: "Alert::trust runs"
    then: "0.75 and 1.0"
    # delegates: va_alert::tests::the_trust_measures_the_distance_to_the_poc_over_the_stop
  }
  scenario a_trade_ends_with_its_session {
    given: "an RTH session and a Globex session"
    when: "session_over runs at 14:59 and 15:00, and at 08:29 and 08:30 the next morning"
    then: "false, true, false, true"
    # delegates: va_alert::tests::a_trade_ends_with_its_session
  }
  scenario rows_are_dated_by_the_sessions_trading_date {
    given: "Monday's RTH session, Sunday 17:00's and Thursday 17:00's Globex sessions"
    when: "trading_date runs"
    then: "Monday, Monday, Friday"
    # delegates: va_alert::tests::rows_are_dated_by_the_sessions_trading_date
  }
}

decision MON-026 "The daily summary compares every executed order with its shadow trade, per strategy and mode, and flags a divergence" {
  status: accepted
  context: "User request 2026-10-26: keep the shadow record (it judges the rule; paper/live measure execution) and add a daily shadow vs paper line to know when they diverge significantly. Each live_orders row pairs with its shadow trade through trade_id. A pair compares when both finished: same outcome when the exits agree (target/won, stop/lost, close/expired); a missed fill when the shadow trade traded and the order was cancelled unfilled; an extra fill when the order filled and the shadow trade never entered; open pairs and pairs where neither traded are left out. Per strategy and mode the section shows today's pairs and the running total: counts, real $ vs shadow $ and the gap. Divergence (running total): at least 5 compared trades and either an average gap of at least $2.50/trade (2 MES ticks) with |t| >= 2, or more than 20% disagreeing (other outcome, missed or extra fill). Measured on the 2026-10-21..23 paper record: 7 pairs, same outcomes, +$3.39/trade, t about 1.6: not a divergence."
  consequences: "+ execution cost per strategy is visible every day, and a drift is flagged. - realized_usd has no commissions (~$1.24/round trip on MES), so real reads slightly better than it is. - the thresholds are first-pass."
}

spec MON-026 {
  requirement MON-026-R1 (EARS) {
    text: "WHEN an executed order and its shadow trade have both finished THEN they SHALL compare as same or other outcome; an order cancelled unfilled or rejected by IB (BML-015) whose shadow trade traded SHALL be a missed fill, a filled order whose shadow trade never entered an extra fill; open pairs and pairs where neither traded SHALL not compare"
    layers: [unit]
    scenarios: [each_order_is_compared_with_its_shadow_trade]
  }
  requirement MON-026-R2 (EARS) {
    text: "WHEN at least 5 trades compare and the average gap is at least $2.50 per trade with |t| >= 2, or more than 20% disagree THEN the strategy SHALL be flagged diverged; with fewer it SHALL not"
    layers: [unit]
    scenarios: [small_or_few_gaps_are_not_a_divergence, a_consistent_gap_or_too_many_disagreements_is_a_divergence]
  }
  requirement MON-026-R3 (EARS) {
    text: "WHEN the daily summary is sent and anything was ever executed THEN it SHALL end with a shadow vs paper/live section per strategy and mode: today's comparison when there is one, the running total and the verdict"
    layers: [unit]
    scenarios: [the_section_shows_today_the_total_and_the_verdict]
  }
  scenario each_order_is_compared_with_its_shadow_trade {
    given: "orders closed at target/stop/close against won/lost/expired shadow trades, a cancelled and a rejected order against won ones, a filled order against an invalidated one, and open pairs"
    when: "exec_compare::compare runs"
    then: "same, same, same, other outcome, missed fill, extra fill, nothing for neither-traded and open"
    # delegates: exec_compare::tests::each_order_is_compared_with_its_shadow_trade
  }
  scenario small_or_few_gaps_are_not_a_divergence {
    given: "the 7 paper pairs of 2026-10-21..23 (+$23.75), and 2 disagreeing pairs"
    when: "Tally::diverged runs"
    then: "not diverged either time"
    # delegates: exec_compare::tests::small_or_few_gaps_are_not_a_divergence
  }
  scenario a_consistent_gap_or_too_many_disagreements_is_a_divergence {
    given: "6 pairs each about $12 worse than shadow; 8 pairs with 2 missed fills"
    when: "Tally::diverged runs"
    then: "diverged both times"
    # delegates: exec_compare::tests::a_consistent_gap_or_too_many_disagreements_is_a_divergence
  }
  scenario the_section_shows_today_the_total_and_the_verdict {
    given: "three paper pairs of fade-priorpoc-va80-1.5r (one missed fill today) and one live fade-roll-overnight pair"
    when: "exec_compare::section runs for 2026-10-23"
    then: "per strategy and mode a Today line, a Total line with real vs shadow $ and the gap, 'ok so far'; nothing when no order exists"
    # delegates: exec_compare::tests::the_section_shows_today_the_total_and_the_verdict
  }
}

decision MON-027 "The three prior-POC fades leave shadow: two lose clearly and the third is flat and fading" {
  status: accepted
  context: "User decision 2026-11-05 ('time to deprecate the shadow strategies that aren't working'; chose fade-priorpoc-va80-1.5r as well when asked). Shadow won/lost record 2026-10-21..2026-11-03: fade-priorpoc-2r 9 resolved, 1 won, 11.1%, -26.7 ticks/trade, -$300, both halves negative; fade-priorpoc-va60-1r 13 resolved, 3 won, 23.1%, -32.3 ticks/trade, -$525, both halves negative; fade-priorpoc-va80-1.5r 12 resolved, 5 won, 41.7%, +1.7 ticks/trade, +$25, first half +$200, second half -$175. Backtests on 51 complete sessions had been positive (2r +$314, va60 +$545, va80 +$605); forward results did not hold that up. fade-va-alert stays: 42 resolved, 59.5%, +1.8 ticks/trade, +$94, flat but only 8 days old (user decision)."
  consequences: "+ Results concentrate on fade-roll-overnight (live), fade-roll-evening and fade-va-alert, and the paper account stops carrying rules that lose. + Removing them costs the live strategy nothing: no slot, cap or order path is shared with it beyond the account cap. - 9 to 13 resolved trades over 7 sessions is a small sample, and the paper executor was down 10-26..11-05, so real fills cover only 10-21..10-23; if this was bad luck, the rules lose their forward test. - Their code and config rows stay, as with earlier retirements, and an open trade still resolves."
}

spec MON-027 {
  requirement MON-027-R1 (EARS) {
    text: "WHEN fade-priorpoc-2r, fade-priorpoc-va60-1r or fade-priorpoc-va80-1.5r would arm THEN it SHALL not, because strategy::is_active is false for them"
    layers: [unit]
    scenarios: [the_prior_poc_fades_are_not_active]
  }
  scenario the_prior_poc_fades_are_not_active {
    given: "the deprecated slugs, including the three prior-POC fades (2026-11-05)"
    when: "strategy::is_active runs for each"
    then: "false"
    # delegates: strategy::tests::deprecated_strategies_are_not_active (bilore-core)
  }
}

decision MON-028 "half-back-rth: the Market Profile half-back on the last 4 completed 30-min periods as an RTH shadow trade — stop-type entry one tick past the midpoint, target one tick before the far extreme, stop one tick past the near extreme" {
  status: accepted
  context: "User decision 2026-11-07 ('go ahead'), after the 2026-11-06 half-back backtest (bilore-ml-rs ML-011, findings 2026-11-06-half-back). Exact rule: reference = the high-low range of the last 4 completed 30-min periods (rolling::RollingLevels, the same periods the fade-roll strategies use), only when it is 64+ ticks; price above its half-back arms a short one tick below it, price below arms a long one tick above it (bilore_ml_rs::half_back::arm_direction / plan / fill_zone, the code the backtest runs); filled at the traded price up to 2 ticks past the trigger, a jump further is a miss; target one tick before the far extreme, stop one tick past the near extreme, skipped if the stop is more than 80 ticks away; 1 MES, one open trade at a time, each (reference, direction) once; a new reference cancels a pending setup (recorded as invalidated), an entered trade keeps its stop and target; RTH 08:30-15:00 CT only, closed at the last RTH price. Evidence: IBKR 1-min bars 2025-10-01 -> 2026-10-01, 451t, 56.2% win, +2.9 ticks/trade, +$1,662, max DD -$819, H1 +$759 / H2 +$904 (below the 5-tick go-live gate); out of sample (recorded ticks 2026-09-30 -> 11-06 as 1-s bars) 67t, +7.9 ticks/trade, +$659. Picked from 216 searched rows: a forward test. Review after ~40 resolved trades: retire if negative or under +2 ticks/trade."
  consequences: "+ an RTH breakout-through-the-midpoint rule next to the fades, measured trade by trade in the daily summary and the go-live gate. - shadow only: the writer never publishes to the order executor, which places limit entries and would fill a stop-type entry at once; paper needs a stop-limit entry first. - deviations from the backtest: the volatility block (SYS-006) stops new setups; after a restart the used (reference, direction) pairs are rebuilt from today's rows by their arm time; the stored stop_ticks of a short is 2 ticks wide (measured from the zone's far end)."
}

spec MON-028 {
  requirement MON-028-R1 (EARS) {
    text: "WHEN 4 completed 30-min periods exist THEN the half-back reference SHALL be their combined high and low, keyed by the latest period's start, and there SHALL be none before that"
    layers: [unit]
    scenarios: [the_range_of_the_last_n_periods_carries_the_latest_start, the_reference_is_the_last_four_periods]
  }
  requirement MON-028-R2 (EARS) {
    text: "WHEN half-back-rth is free in RTH and the reference is 64+ ticks THEN a pending stop-type trade SHALL be armed toward the far extreme with the ML-011 entry zone, stop and target, unless that (reference, direction) was already used today"
    layers: [unit]
    scenarios: [a_setup_is_a_stop_entry_toward_the_far_extreme, a_narrow_reference_or_a_used_direction_arms_nothing, only_rth_opens_setups, the_config_pins_the_evidence]
  }
  requirement MON-028-R3 (EARS) {
    text: "WHEN a pending half-back trade's reference changes or price jumps past its fill zone THEN it SHALL be cancelled as invalidated, an entered trade SHALL keep running, and after a restart the used pairs SHALL be rebuilt from today's arm times"
    layers: [unit]
    scenarios: [a_new_reference_or_a_jump_cancels_a_pending_setup, a_restart_restores_the_used_directions]
  }
  scenario the_range_of_the_last_n_periods_carries_the_latest_start {
    given: "ticks in the 09:00, 09:30 and 10:00 periods"
    when: "RollingLevels::range(2) is asked at 10:05"
    then: "the high and low of 09:00-10:00 keyed by 09:30; range(3) is None"
    # delegates: rolling::tests::the_range_of_the_last_n_periods_carries_the_latest_start
  }
  scenario the_reference_is_the_last_four_periods {
    given: "four completed periods from 08:30 to 10:30 with a high of 7720 and a low of 7700"
    when: "half_back::reference runs at 10:35, and after only three periods"
    then: "RefRange 7700-7720 keyed by the 10:00 period; None with three"
    # delegates: half_back::tests::the_reference_is_the_last_four_periods
  }
  scenario a_setup_is_a_stop_entry_toward_the_far_extreme {
    given: "reference 7700-7720 (80 ticks)"
    when: "price 7715 and price 7705 arm"
    then: "Pending Short, zone 7709.25-7709.75, stop 7720.25, target 7700.25; Pending Long, zone 7710.25-7710.75, stop 7699.75, target 7719.75"
    # delegates: half_back::tests::a_setup_is_a_stop_entry_toward_the_far_extreme
  }
  scenario a_narrow_reference_or_a_used_direction_arms_nothing {
    given: "a 60-tick reference; an 80-tick one whose short was used"
    when: "price above the half-back arms"
    then: "no setup for either"
    # delegates: half_back::tests::a_narrow_reference_or_a_used_direction_arms_nothing
  }
  scenario only_rth_opens_setups {
    given: "08:29, 08:30, 14:59, 15:00"
    when: "in_window runs"
    then: "false, true, true, false"
    # delegates: half_back::tests::only_rth_opens_setups
  }
  scenario the_config_pins_the_evidence {
    given: "half_back::params and PERIODS"
    when: "read"
    then: "4 periods, 64-tick minimum, full stop, 80-tick maximum, 0.25 tick"
    # delegates: half_back::tests::the_config_pins_the_evidence
  }
  scenario a_new_reference_or_a_jump_cancels_a_pending_setup {
    given: "a pending short keyed by reference A, zone 7709.25-7709.75; and the same trade entered"
    when: "reference B appears, or price trades 7709.00 under A"
    then: "cancels is true for the pending one in both cases and cancel marks it invalidated; false for the entered one"
    # delegates: half_back::tests::a_new_reference_or_a_jump_cancels_a_pending_setup
  }
  scenario a_restart_restores_the_used_directions {
    given: "today's rows: a short armed at 09:47 CT and a long at 10:02 CT"
    when: "used_from_signals runs"
    then: "(09:00 key, Short) and (09:30 key, Long) — each keyed by the period completed before its arm time"
    # delegates: half_back::tests::a_restart_restores_the_used_directions
  }
}

decision MON-029 "Pause limits: the daily summary checks each strategy with limits against its backtest's own worst case — drawdown from the peak and losing weeks in a row — and says when to pause it" {
  status: accepted
  context: "User, 2026-11-16 ('what should be the strategy for calibrating the live strategies, just back test them? I think fade overnight is not having positive results lately'; 'ok go ahead' to: pause only when results break the backtest's bad cases, re-validate monthly, never re-tune on recent weeks). fade-roll-overnight's year backtest (ROLL_DUMP of backtest_rolling_levels, Globex 02:00-08:30, N16, 48t/1R, 2 ticks cost, 53 weeks): +$42/week mean, sd $185, 23 losing weeks, at most 5 in a row, max drawdown -$1,162.50. Forward: live +$295 on 27 closed trades since 10-26, shadow week of 11-09 -$81 - inside the backtest's range. Limits in bilore-ml/config/trading_rules.toml [pause_limits.<slug>] (max_drawdown_usd, max_losing_weeks), read each summary; fade-roll-overnight: 1200 and 6, just past the backtest's worst. The record is the strategy's resolved shadow trades (won, lost, expired, pnl_dollars) in order: drawdown = the running total minus its peak now; losing weeks = the trailing run of Monday-based weeks (by session_date) with a negative total. The summary only advises (bilore disable <slug>); it never disables."
  consequences: "+ a losing week no longer reads as a broken strategy, and a real break is called the same day. + the limits sit next to the evidence that set them. - shadow, not live, fills: a touch-only target counts as a win in shadow (#63, 11-11), so the shadow record is slightly optimistic. - advisory: the user still decides."
}

spec MON-029 {
  requirement MON-029-R1 (EARS) {
    text: "WHEN trading_rules.toml has [pause_limits.<slug>] tables THEN each SHALL give that strategy a max drawdown in dollars and a max number of losing weeks in a row; a table missing either, or a non-positive value, SHALL be an error"
    layers: [unit]
    scenarios: [pause_limits_are_read_per_strategy]
  }
  requirement MON-029-R2 (EARS) {
    text: "WHEN a strategy with limits is checked THEN its drawdown SHALL be the running total of its resolved shadow trades minus the peak, its losing weeks the trailing run of negative Monday-based weeks, and it SHALL be broken when the drawdown reaches the limit or the run reaches the limit"
    layers: [unit]
    scenarios: [drawdown_and_losing_weeks_are_measured_from_the_record]
  }
  requirement MON-029-R3 (EARS) {
    text: "WHEN the daily summary is built and any strategy has limits THEN a Pause limits section SHALL list each one's drawdown and losing weeks against its limits, ok or a pause advice naming bilore disable <slug>"
    layers: [unit]
    scenarios: [the_summary_section_advises_a_pause]
  }
  scenario pause_limits_are_read_per_strategy {
    given: "[pause_limits.fade-roll-overnight] max_drawdown_usd = 1200, max_losing_weeks = 6; a file without the section; a table with max_losing_weeks = 0"
    when: "read_limits parses them"
    then: "fade-roll-overnight 1200 / 6; none; an error"
    # delegates: pause_limits::tests::pause_limits_are_read_per_strategy
  }
  scenario drawdown_and_losing_weeks_are_measured_from_the_record {
    given: "trades up to a +$300 peak, then -$200, across weeks ending in two negative weeks"
    when: "status runs with limits 250 / 3 and 150 / 2"
    then: "drawdown -$200 and 2 losing weeks: within 250 / 3; broken at 150 / 2"
    # delegates: pause_limits::tests::drawdown_and_losing_weeks_are_measured_from_the_record
  }
  scenario the_summary_section_advises_a_pause {
    given: "one strategy within its limits and one past them"
    when: "section renders"
    then: "the first reads ok; the second reads PAUSE with 'bilore disable <slug>' and re-validate"
    # delegates: pause_limits::tests::the_summary_section_advises_a_pause
  }
}

decision MON-030 "Burst alert for manual trading: a Telegram message when the 5-minute move is 5+ pt and price has pulled back 1+ pt from its extreme, naming the fade and how many of the pre-trade lights are green" {
  status: accepted
  context: "User, 2026-12-01: 'send a telegram message when there is all green in the indicators', then 'the most important is burst >5 and noise <5, and then how many of the other indicators are in green'. Different from the value-area alert (MON-011: price outside the developing value area, normal profile shape, 2 of 3 factors): over 2026-10-08..11-27 only 10 of 122 burst moments came within 5 minutes of a value-area alert. Checked on the user's 612 trades Apr-Nov 27 (the 11-24 +$2,615 outlier out) before building: strict all green (Noise < 2 with a burst) happened once in 54 days. Noise < 5 cut the user's best group (bursts 5+ at Noise 5+: 71%, +$3,339, n=42), so Noise is a light, not a condition. Fading a 5+ pt burst 1+ pt off its extreme was the user's most consistent group: 67%, +$1,935 (n=36) Apr-Sep 14 and 69%, +$1,901 (n=29) Sep 15-Nov 27. Taken mechanically, the same entries lost in every period of the 2026-11-27 study (bilore-ml-rs docs/findings/2026-11-27-rule-search.md): the alert asks the user to look, it doesn't trade. On recorded ticks Sep-Nov it would have fired about 22 times a trading day with the 10-minute rest."
  consequences: "+ the user's best setup reaches the phone without the cockpit open; the lights say what else agrees. - about one message an hour around the clock; the green count is not itself tested as an edge (n too small per count)."
}

spec MON-030 {
  requirement MON-030-R1 (EARS) {
    text: "WHEN the tape metrics show a 5-minute move of at least 5 pt and price at least 1 pt back from that move's 5-minute extreme THEN a burst alert SHALL name the fade (Short after a move up, Long after a move down), and no alert SHALL exist otherwise"
    layers: [unit]
    scenarios: [a_five_point_burst_pulled_back_a_point_alerts_the_fade]
  }
  requirement MON-030-R2 (EARS) {
    text: "WHEN a burst alert is built THEN it SHALL carry five lights for the fade — Active tape, Noise under 2 pt/min, not fading a 15+ pt hour, no absorption against the fade, no release window — and count the green ones"
    layers: [unit]
    scenarios: [the_burst_alert_counts_its_green_lights]
  }
  requirement MON-030-R3 (EARS) {
    text: "WHEN a burst alert is due THEN it SHALL be sent at most once per 10 minutes per symbol, from live ticks only, with the burst, the fade, the distance from the extreme, the green count, each light and the user's record"
    layers: [unit]
    scenarios: [the_burst_alert_rests_ten_minutes, the_burst_alert_message_names_the_fade_and_the_lights]
  }
  scenario a_five_point_burst_pulled_back_a_point_alerts_the_fade {
    given: "metrics with a +6.50 burst 1.50 off the high, the same 0.50 off, a +4.50 burst 2 off, and a -7 burst 1 off the low"
    when: "burst_alert::evaluate runs"
    then: "Short for the first, none for the next two, Long for the last"
    # delegates: burst_alert::tests::a_five_point_burst_pulled_back_a_point_alerts_the_fade
  }
  scenario the_burst_alert_counts_its_green_lights {
    given: "a short fade with an Active tape, Noise 3.25, a 20-pt hour up being faded, buying flow (not against a short) and no release; then Quiet, Noise 1.50, a 5-pt hour, a release window"
    when: "burst_alert::evaluate runs"
    then: "3 of 5 green (Active, absorption, no release), then 3 of 5 (Noise, hour, absorption)"
    # delegates: burst_alert::tests::the_burst_alert_counts_its_green_lights
  }
  scenario the_burst_alert_rests_ten_minutes {
    given: "an alert sent at 09:00"
    when: "the throttle is asked at 09:05, 09:09:59 and 09:10"
    then: "no, no, yes"
    # delegates: burst_alert::tests::the_burst_alert_rests_ten_minutes
  }
  scenario the_burst_alert_message_names_the_fade_and_the_lights {
    given: "a +6.50 burst, last 7756.50, 1.50 off the 7758 high, Noise 3.25 and a 20-pt hour being faded (3 of 5 green)"
    when: "burst_alert::message runs"
    then: "the symbol, 'Burst ↑ +6.50 pt in 5 min', 'fade = SHORT', '1.50 pt off the high 7758.00', '3 of 5 green', one line per light and the 68%, n=65 record"
    # delegates: burst_alert::tests::the_burst_alert_message_names_the_fade_and_the_lights
  }
}
