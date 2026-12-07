//! Streams stamped on another clock. A device that stamps its messages with its own clock (the header stamps) can sit
//! seconds or minutes from the clock the recorder logs them on. When tf was written on the log clock and the scans
//! weren't, the scans' stamps are moved onto it by this offset, keeping their own spacing (the build tries both and
//! keeps whichever tf covers). Nothing here knows any sensor.

/// Offsets smaller than this are delivery latency, not another clock.
pub const TOLERANCE_SECONDS: f64 = 0.5;

/// What to add to a stream's header stamps to put them on the log clock, from (log time, header stamp) samples: the
/// smallest log - stamp (delivery only ever adds latency), when that's beyond TOLERANCE_SECONDS; else 0. Unstamped
/// samples (stamp 0) don't count.
pub fn offset(samples: impl IntoIterator<Item = (f64, f64)>) -> f64 {
    let smallest = samples.into_iter().filter(|(_, stamp)| *stamp > 0.0).map(|(log, stamp)| log - stamp).fold(f64::INFINITY, f64::min);
    if smallest.is_finite() && smallest.abs() > TOLERANCE_SECONDS {
        smallest
    } else {
        0.0
    }
}

/// `offset` for a stream the steps pair by header stamp: what puts `stream`'s headers on its log clock (0 when they're
/// on it already), or an error when its headers aren't one constant offset from its log times (a clock that jumps or
/// drifts), which no shift can reconcile. Samples are (log time, header stamp).
pub fn onto_log_clock(stream: &str, samples: &[(f64, f64)]) -> anyhow::Result<f64> {
    let shift = offset(samples.iter().copied());
    if shift == 0.0 {
        return Ok(0.0);
    }
    // a constant offset leaves only delivery latency: the stamps, shifted, sit just behind their log times
    let mut late: Vec<f64> = samples.iter().filter(|(_, stamp)| *stamp > 0.0).map(|(log, stamp)| log - (stamp + shift)).collect();
    late.sort_by(f64::total_cmp);
    let median = late[late.len() / 2];
    if median > TOLERANCE_SECONDS {
        anyhow::bail!(
            "{stream}'s header stamps are on another clock than its log times ({shift:+.1} s at best) and not by one constant offset (half its messages then land over {median:.1} s from their log time): its clocks can't be reconciled; fix the stamps (dtk data clocks) or name another stream"
        );
    }
    Ok(shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_minutes_behind_is_shifted_and_latency_is_not() {
        // a device clock 143 s behind, delivered 10 to 40 ms late
        let behind: Vec<(f64, f64)> = (0..50).map(|i| (1000.0 + i as f64 * 0.1, 857.0 + i as f64 * 0.1 - 0.01 - (i % 4) as f64 * 0.01)).collect();
        assert!((offset(behind) - 143.0).abs() < 0.02);
        let late: Vec<(f64, f64)> = (0..50).map(|i| (1000.0 + i as f64 * 0.1, 1000.0 + i as f64 * 0.1 - 0.04)).collect();
        assert_eq!(offset(late), 0.0);
        // stamps ahead of the log clock shift back
        assert!((offset([(10.0, 70.0), (11.0, 71.0)]) + 60.0).abs() < 1e-9);
        // unstamped messages say nothing
        assert_eq!(offset([(10.0, 0.0)]), 0.0);
    }

    #[test]
    fn a_stream_on_boot_time_is_put_on_the_log_clock_and_a_drifting_one_is_refused() {
        // Point-LIO's odometry stamped with seconds since boot, logged on the wall clock
        let boot: Vec<(f64, f64)> = (0..100).map(|i| (1.78e9 + i as f64 * 0.04, 115.0 + i as f64 * 0.04 - 0.005)).collect();
        let shift = onto_log_clock("pointlio_odometry", &boot).unwrap();
        assert!((shift - (1.78e9 - 115.0 + 0.005)).abs() < 1e-3, "{shift}");
        let on_it: Vec<(f64, f64)> = (0..10).map(|i| (100.0 + i as f64, 100.0 + i as f64 - 0.02)).collect();
        assert_eq!(onto_log_clock("lidar", &on_it).unwrap(), 0.0);
        // a clock running 10% fast: no one shift fits
        let drifting: Vec<(f64, f64)> = (0..100).map(|i| (1000.0 + i as f64, 10.0 + i as f64 * 1.1)).collect();
        let error = onto_log_clock("odometry", &drifting).unwrap_err().to_string();
        assert!(error.contains("odometry") && error.contains("can't be reconciled"), "{error}");
    }
}
