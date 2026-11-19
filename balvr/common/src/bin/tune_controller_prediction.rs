//! Offline Beat Saber controller prediction evaluator & parameter tuner.
//!
//! Reads a raw 270 Hz `tracking_trace.csv` recorded by BALVR (`Extra -> Logging -> Record
//! controller tracking trace`), compares predicted 1.0 m saber-tip poses at `t + mtp` against
//! the actual measured ground-truth pose at `t + mtp` from the same recording, diagnoses raw
//! velocity-probe accuracy, and grid-searches `(prediction_scale, max_prediction_ms,
//! swing_reversal_damping)`.
//!
//! Usage:
//!   cargo run --release -p balvr_common --bin tune_controller_prediction -- path\to\tracking_trace.csv [--mtp-ms 38]

use balvr_common::{
    DeviceMotion, Pose,
    glam::{Quat, Vec3},
};
use std::{
    env,
    fs::File,
    io::{BufRead, BufReader},
    process,
};

/// Standard Beat Saber blade length (1.0 m forward along OpenXR controller `-Z`).
const SABER_TIP_LOCAL: Vec3 = Vec3::new(0.0, 0.0, -1.0);
/// Maximum gap allowed when interpolating ground-truth future poses (skip dropouts/pauses).
const MAX_INTERP_GAP_NS: u64 = 20_000_000;

#[derive(Clone, Copy, Debug)]
struct Sample {
    ts_ns: u64,
    mtp_ns: u64,
    motion: DeviceMotion,
}

#[derive(Clone, Copy, Debug)]
struct PreparedSample {
    motion: DeviceMotion,
    lin_acc: Vec3,
    ang_acc: Vec3,
    mtp_s: f32,
    truth_pose: Pose,
    truth_tip: Vec3,
    /// Unit direction of current saber-tip velocity (for signed overshoot / lead-lag).
    tip_vel_dir: Vec3,
    ang_speed: f32,
    ang_decel: f32,
}

#[derive(Clone, Copy, Debug)]
struct Params {
    scale: f32,
    max_ms: u64,
    damping: f32,
}

#[derive(Clone, Debug)]
struct EvalMetrics {
    params: Params,
    active_rms_cm: f32,
    active_p95_cm: f32,
    active_orient_rms_deg: f32,
    reversal_rms_cm: f32,
    reversal_overshoot_cm: f32,
    steady_rms_cm: f32,
    steady_lead_cm: f32,
    composite_cm: f32,
}

fn saber_tip(pose: Pose) -> Vec3 {
    pose.position + pose.orientation * SABER_TIP_LOCAL
}

fn orientation_error_deg(a: Quat, b: Quat) -> f32 {
    let dot = a.normalize().dot(b.normalize()).abs().clamp(0.0, 1.0);
    (2.0 * dot.acos()).to_degrees()
}

fn interpolate_pose(samples: &[Sample], target_ns: u64) -> Option<Pose> {
    let idx = samples.partition_point(|s| s.ts_ns < target_ns);
    if idx == 0 || idx >= samples.len() {
        return None;
    }
    let a = &samples[idx - 1];
    let b = &samples[idx];
    let span = b.ts_ns.saturating_sub(a.ts_ns);
    if span == 0 || span > MAX_INTERP_GAP_NS {
        return None;
    }
    let t = (target_ns - a.ts_ns) as f32 / span as f32;
    let qa = a.motion.pose.orientation.normalize();
    let mut qb = b.motion.pose.orientation.normalize();
    if qa.dot(qb) < 0.0 {
        qb = -qb;
    }
    Some(Pose {
        position: a.motion.pose.position.lerp(b.motion.pose.position, t),
        orientation: qa.slerp(qb, t).normalize(),
    })
}

/// Mirrors `TrackingManager::get_device_acceleration` (6-30 ms preferred, 2-40 ms fallback,
/// clamped to 200 m/s^2 linear and 3000 rad/s^2 angular).
fn estimate_acceleration(samples: &[Sample], idx: usize) -> (Vec3, Vec3) {
    const MIN_LOOKBACK_NS: u64 = 6_000_000;
    const MAX_LOOKBACK_NS: u64 = 30_000_000;
    const FALLBACK_MIN_NS: u64 = 2_000_000;
    const FALLBACK_MAX_NS: u64 = 40_000_000;
    const MAX_LINEAR_ACCEL: f32 = 200.0;
    const MAX_ANGULAR_ACCEL: f32 = 3000.0;

    let current = &samples[idx];
    let mut preferred = None;
    let mut fallback = None;

    for prev in samples[..idx].iter().rev() {
        let Some(dt_ns) = current.ts_ns.checked_sub(prev.ts_ns) else {
            continue;
        };
        if dt_ns > FALLBACK_MAX_NS {
            break;
        }
        if (MIN_LOOKBACK_NS..=MAX_LOOKBACK_NS).contains(&dt_ns) {
            preferred = Some((dt_ns, prev.motion));
            break;
        }
        if fallback.is_none() && (FALLBACK_MIN_NS..=FALLBACK_MAX_NS).contains(&dt_ns) {
            fallback = Some((dt_ns, prev.motion));
        }
    }
    let Some((dt_ns, prev)) = preferred.or(fallback) else {
        return (Vec3::ZERO, Vec3::ZERO);
    };
    let dt_s = dt_ns as f32 * 1e-9;
    if dt_s <= f32::EPSILON {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let lin_acc = ((current.motion.linear_velocity - prev.linear_velocity) / dt_s)
        .clamp_length_max(MAX_LINEAR_ACCEL);
    let ang_acc = ((current.motion.angular_velocity - prev.angular_velocity) / dt_s)
        .clamp_length_max(MAX_ANGULAR_ACCEL);
    (lin_acc, ang_acc)
}

fn prepare_hand(samples: &[Sample], mtp_override_ms: Option<f32>) -> Vec<PreparedSample> {
    let mut prepared = Vec::with_capacity(samples.len());
    for i in 0..samples.len() {
        let s = &samples[i];
        let mtp_ns = match mtp_override_ms {
            Some(ms) => (ms.max(0.0) * 1_000_000.0) as u64,
            None => s.mtp_ns,
        };
        if mtp_ns == 0 {
            continue;
        }
        let Some(truth_pose) = interpolate_pose(samples, s.ts_ns.saturating_add(mtp_ns)) else {
            continue;
        };
        let (lin_acc, ang_acc) = estimate_acceleration(samples, i);
        let tip_vel = s.motion.linear_velocity
            + s.motion
                .angular_velocity
                .cross(s.motion.pose.orientation * SABER_TIP_LOCAL);
        let tip_vel_dir = tip_vel.normalize_or_zero();
        let ang_speed = s.motion.angular_velocity.length();
        let ang_decel = if ang_speed > 1e-3 {
            -ang_acc.dot(s.motion.angular_velocity) / ang_speed
        } else {
            0.0
        };
        prepared.push(PreparedSample {
            motion: s.motion,
            lin_acc,
            ang_acc,
            mtp_s: mtp_ns as f32 * 1e-9,
            truth_pose,
            truth_tip: saber_tip(truth_pose),
            tip_vel_dir,
            ang_speed,
            ang_decel,
        });
    }
    prepared
}

fn evaluate(prepared: &[PreparedSample], params: Params) -> EvalMetrics {
    let max_s = params.max_ms as f32 * 1e-3;

    let mut active_errs = Vec::with_capacity(prepared.len());
    let mut active_sq = 0.0f64;
    let mut active_orient_sq = 0.0f64;

    let mut rev_sq = 0.0f64;
    let mut rev_signed_sum = 0.0f64;
    let mut rev_count = 0usize;

    let mut steady_sq = 0.0f64;
    let mut steady_signed_sum = 0.0f64;
    let mut steady_count = 0usize;

    for s in prepared {
        let dt_s = (s.mtp_s * params.scale).clamp(0.0, max_s);
        let pred = s
            .motion
            .predict_damped(dt_s, s.lin_acc, s.ang_acc, params.damping);
        let pred_tip = saber_tip(pred.pose);
        let err_vec = pred_tip - s.truth_tip;
        let err_cm = err_vec.length() * 100.0;
        let signed_cm = err_vec.dot(s.tip_vel_dir) * 100.0;

        if s.ang_speed >= 3.0 {
            active_errs.push(err_cm);
            active_sq += (err_cm as f64) * (err_cm as f64);
            let o_deg = orientation_error_deg(pred.pose.orientation, s.truth_pose.orientation);
            active_orient_sq += (o_deg as f64) * (o_deg as f64);
        }
        if s.ang_speed >= 4.0 && s.ang_decel >= 60.0 {
            rev_sq += (err_cm as f64) * (err_cm as f64);
            rev_signed_sum += signed_cm as f64;
            rev_count += 1;
        }
        if s.ang_speed >= 6.0 && s.ang_decel <= 20.0 {
            steady_sq += (err_cm as f64) * (err_cm as f64);
            steady_signed_sum += signed_cm as f64;
            steady_count += 1;
        }
    }

    let rms = |sq: f64, n: usize| -> f32 {
        if n == 0 {
            0.0
        } else {
            (sq / n as f64).sqrt() as f32
        }
    };

    let active_rms_cm = rms(active_sq, active_errs.len());
    let active_orient_rms_deg = rms(active_orient_sq, active_errs.len());
    active_errs.sort_by(|a, b| a.total_cmp(b));
    let active_p95_cm = if active_errs.is_empty() {
        0.0
    } else {
        active_errs[((active_errs.len() as f32 * 0.95) as usize).min(active_errs.len() - 1)]
    };

    let reversal_rms_cm = rms(rev_sq, rev_count);
    let reversal_overshoot_cm = if rev_count == 0 {
        0.0
    } else {
        (rev_signed_sum / rev_count as f64) as f32
    };
    let steady_rms_cm = rms(steady_sq, steady_count);
    let steady_lead_cm = if steady_count == 0 {
        0.0
    } else {
        (steady_signed_sum / steady_count as f64) as f32
    };

    // Composite Beat Saber score: prioritizes low overall active-swing error while penalizing
    // reversal-apex overshoot ("swing bug") and excessive steady-swing lag.
    let composite_cm = active_rms_cm
        + 0.45 * reversal_overshoot_cm.max(0.0)
        + 0.25 * (-steady_lead_cm).max(0.0)
        + 0.15 * reversal_rms_cm;

    EvalMetrics {
        params,
        active_rms_cm,
        active_p95_cm,
        active_orient_rms_deg,
        reversal_rms_cm,
        reversal_overshoot_cm,
        steady_rms_cm,
        steady_lead_cm,
        composite_cm,
    }
}

/// Checks how closely the recorded angular velocity matches the true centered quaternion
/// derivative `(q(t + 4ms) * q(t - 4ms)^-1) / 8ms` to verify Item #1's velocity probe.
fn diagnose_velocity_probe(samples: &[Sample]) -> Option<(f32, f32, usize)> {
    const HALF_WIN_NS: u64 = 4_000_000;
    let mut err_sq = 0.0f64;
    let mut ratio_sum = 0.0f64;
    let mut count = 0usize;

    for s in samples {
        let Some(t_prev) = s.ts_ns.checked_sub(HALF_WIN_NS) else {
            continue;
        };
        let t_next = s.ts_ns.saturating_add(HALF_WIN_NS);
        let (Some(p_prev), Some(p_next)) = (
            interpolate_pose(samples, t_prev),
            interpolate_pose(samples, t_next),
        ) else {
            continue;
        };
        let mut dq = (p_next.orientation * p_prev.orientation.conjugate()).normalize();
        if dq.w < 0.0 {
            dq = -dq;
        }
        let true_w = dq.to_scaled_axis() / (2.0 * HALF_WIN_NS as f32 * 1e-9);
        let true_speed = true_w.length();
        if true_speed < 4.0 {
            continue;
        }
        let err = (s.motion.angular_velocity - true_w).length();
        err_sq += (err as f64) * (err as f64);
        ratio_sum += (s.motion.angular_velocity.dot(true_w) / (true_speed * true_speed)) as f64;
        count += 1;
    }

    (count > 0).then(|| {
        (
            (err_sq / count as f64).sqrt() as f32,
            (ratio_sum / count as f64) as f32,
            count,
        )
    })
}

fn parse_csv(path: &str) -> Result<(Vec<Sample>, Vec<Sample>), String> {
    let file = File::open(path).map_err(|e| format!("failed to open {path}: {e}"))?;
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (line_idx, line) in BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| format!("read error at line {}: {e}", line_idx + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("ts_ns,") {
            continue;
        }
        let cols: Vec<&str> = trimmed.split(',').collect();
        if cols.len() != 16 {
            continue;
        }
        let Ok(ts_ns) = cols[0].parse::<u64>() else {
            continue;
        };
        let Ok(mtp_ns) = cols[1].parse::<u64>() else {
            continue;
        };
        let hand = cols[2];
        let mut f = [0.0f32; 13];
        let mut ok = true;
        for (dst, raw) in f.iter_mut().zip(&cols[3..16]) {
            match raw.parse::<f32>() {
                Ok(v) if v.is_finite() => *dst = v,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        let q = Quat::from_xyzw(f[3], f[4], f[5], f[6]);
        if q.length_squared() < 1e-6 {
            continue;
        }
        let sample = Sample {
            ts_ns,
            mtp_ns,
            motion: DeviceMotion {
                pose: Pose {
                    position: Vec3::new(f[0], f[1], f[2]),
                    orientation: q.normalize(),
                },
                linear_velocity: Vec3::new(f[7], f[8], f[9]),
                angular_velocity: Vec3::new(f[10], f[11], f[12]),
            },
        };
        match hand {
            "L" => left.push(sample),
            "R" => right.push(sample),
            _ => {}
        }
    }
    left.sort_by_key(|s| s.ts_ns);
    right.sort_by_key(|s| s.ts_ns);
    left.dedup_by_key(|s| s.ts_ns);
    right.dedup_by_key(|s| s.ts_ns);
    Ok((left, right))
}

fn print_row(label: &str, m: &EvalMetrics) {
    println!(
        "{label:<28} | {:>4.2} | {:>4}ms | {:>4.2} | {:>6.2} | {:>6.2} | {:>5.2} | {:>6.2} | {:>+7.2} | {:>6.2} | {:>+6.2}",
        m.params.scale,
        m.params.max_ms,
        m.params.damping,
        m.active_rms_cm,
        m.active_p95_cm,
        m.active_orient_rms_deg,
        m.reversal_rms_cm,
        m.reversal_overshoot_cm,
        m.steady_rms_cm,
        m.steady_lead_cm,
    );
}

fn print_header() {
    println!(
        "{:<28} | {:>4} | {:>6} | {:>4} | {:>6} | {:>6} | {:>5} | {:>6} | {:>7} | {:>6} | {:>6}",
        "Preset",
        "Scl",
        "MaxMs",
        "Damp",
        "ActRMS",
        "ActP95",
        "Deg",
        "RevRMS",
        "RevOvr",
        "StdRMS",
        "StdLd"
    );
    println!("{}", "-".repeat(115));
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!(
            "Usage: tune_controller_prediction <tracking_trace.csv> [--mtp-ms <override_ms>]"
        );
        process::exit(1);
    }

    let mut trace_path = None;
    let mut mtp_override_ms = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--mtp-ms" {
            if let Some(val) = args.get(i + 1) {
                mtp_override_ms = val.parse::<f32>().ok();
                i += 2;
                continue;
            }
        } else if trace_path.is_none() {
            trace_path = Some(args[i].clone());
        }
        i += 1;
    }

    let Some(path) = trace_path else {
        eprintln!("Missing path to tracking_trace.csv");
        process::exit(1);
    };

    let (left, right) = match parse_csv(&path) {
        Ok(data) => data,
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    };

    if left.is_empty() && right.is_empty() {
        eprintln!("No valid controller samples found in {path}");
        process::exit(1);
    }

    let mut prepared = prepare_hand(&left, mtp_override_ms);
    prepared.extend(prepare_hand(&right, mtp_override_ms));

    let duration_s = [left.as_slice(), right.as_slice()]
        .into_iter()
        .filter_map(|s| {
            let first = s.first()?.ts_ns;
            let last = s.last()?.ts_ns;
            Some((last.saturating_sub(first)) as f64 * 1e-9)
        })
        .fold(0.0f64, f64::max);

    let mut mtps: Vec<f32> = prepared.iter().map(|s| s.mtp_s * 1000.0).collect();
    mtps.sort_by(|a, b| a.total_cmp(b));
    let med_mtp = mtps.get(mtps.len() / 2).copied().unwrap_or(0.0);
    let p95_mtp = mtps
        .get(((mtps.len() as f32 * 0.95) as usize).min(mtps.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0);

    let active_n = prepared.iter().filter(|s| s.ang_speed >= 3.0).count();
    let rev_n = prepared
        .iter()
        .filter(|s| s.ang_speed >= 4.0 && s.ang_decel >= 60.0)
        .count();
    let steady_n = prepared
        .iter()
        .filter(|s| s.ang_speed >= 6.0 && s.ang_decel <= 20.0)
        .count();
    let peak_w = prepared.iter().map(|s| s.ang_speed).fold(0.0f32, f32::max);
    let peak_a = prepared
        .iter()
        .map(|s| s.ang_acc.length())
        .fold(0.0f32, f32::max);

    println!("=== Trace Summary ({path}) ===");
    println!(
        "Duration: {:.1}s | Raw samples: L={} R={} ({:.0} Hz/hand) | Evaluated: {}",
        duration_s,
        left.len(),
        right.len(),
        if duration_s > 0.1 {
            left.len().max(right.len()) as f64 / duration_s
        } else {
            0.0
        },
        prepared.len()
    );
    println!(
        "MTP latency: median={:.1}ms p95={:.1}ms{} | Peak |w|={:.1} rad/s ({:.0} deg/s), peak |a|={:.0} rad/s^2",
        med_mtp,
        p95_mtp,
        mtp_override_ms.map_or(String::new(), |ms| format!(" (overridden to {ms:.1}ms)")),
        peak_w,
        peak_w.to_degrees(),
        peak_a
    );
    println!(
        "Regimes: active={} ({:.0}%), reversals={} ({:.0}%), steady_cuts={} ({:.0}%)",
        active_n,
        100.0 * active_n as f32 / prepared.len().max(1) as f32,
        rev_n,
        100.0 * rev_n as f32 / prepared.len().max(1) as f32,
        steady_n,
        100.0 * steady_n as f32 / prepared.len().max(1) as f32,
    );

    for (label, hand) in [("Left", &left), ("Right", &right)] {
        if let Some((rms_err, gain, n)) = diagnose_velocity_probe(hand) {
            println!(
                "Velocity probe check ({label}, n={n}): RMS |w_rec - w_true|={rms_err:.2} rad/s, gain_ratio={gain:.3} (1.000 = ideal)"
            );
        }
    }

    println!(
        "\n=== Baselines (1.0 m saber-tip error in cm; RevOvr > 0 = overshoot, StdLd < 0 = lag) ==="
    );
    print_header();
    let baselines = [
        (
            "No prediction",
            Params {
                scale: 0.0,
                max_ms: 0,
                damping: 0.0,
            },
        ),
        (
            "Old BALVR linear",
            Params {
                scale: 1.0,
                max_ms: 100,
                damping: 0.0,
            },
        ),
        (
            "Current default (1.0/50/0.6)",
            Params {
                scale: 1.0,
                max_ms: 50,
                damping: 0.6,
            },
        ),
        (
            "Starter BS (0.70/30/0.75)",
            Params {
                scale: 0.70,
                max_ms: 30,
                damping: 0.75,
            },
        ),
    ];
    for (name, p) in baselines {
        print_row(name, &evaluate(&prepared, p));
    }

    let scales = [
        0.30, 0.40, 0.50, 0.55, 0.60, 0.65, 0.70, 0.75, 0.80, 0.85, 0.90, 0.95, 1.00, 1.05, 1.10,
    ];
    let max_mss = [15, 20, 25, 30, 35, 40, 50, 75];
    let dampings = [
        0.0, 0.25, 0.40, 0.50, 0.60, 0.70, 0.75, 0.80, 0.85, 0.90, 1.00,
    ];

    let mut results = Vec::with_capacity(scales.len() * max_mss.len() * dampings.len());
    for &scale in &scales {
        for &max_ms in &max_mss {
            for &damping in &dampings {
                results.push(evaluate(
                    &prepared,
                    Params {
                        scale,
                        max_ms,
                        damping,
                    },
                ));
            }
        }
    }

    results.sort_by(|a, b| a.active_rms_cm.total_cmp(&b.active_rms_cm));
    println!("\n=== Top 10 by Active-Swing Saber-Tip RMS Error ===");
    print_header();
    for (rank, m) in results.iter().take(10).enumerate() {
        print_row(&format!("RMS #{:2}", rank + 1), m);
    }

    results.sort_by(|a, b| a.composite_cm.total_cmp(&b.composite_cm));
    println!(
        "\n=== Top 10 by Beat Saber Composite Score (low RMS + minimal reversal overshoot & steady lag) ==="
    );
    print_header();
    for (rank, m) in results.iter().take(10).enumerate() {
        print_row(&format!("BS  #{:2}", rank + 1), m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generates a realistic 270 Hz sinusoidal wrist-flick swing (4 Hz, +/-45 deg, peak ~19.7 rad/s)
    /// and verifies that damped prediction beats raw linear prediction on both RMS and reversal overshoot.
    #[test]
    fn damped_prediction_beats_linear_on_synthetic_expert_plus_wrist_flicks() {
        let freq_hz = 4.0f32;
        let omega_mod = 2.0 * std::f32::consts::PI * freq_hz;
        let amp_rad = 45.0f32.to_radians();
        let mtp_ns = 40_000_000u64;
        let dt_ns = 3_703_704u64; // ~270 Hz

        let mut samples = Vec::new();
        for i in 0..800u64 {
            let ts_ns = i * dt_ns;
            let t = ts_ns as f32 * 1e-9;
            let theta = amp_rad * (omega_mod * t).sin();
            let dtheta = amp_rad * omega_mod * (omega_mod * t).cos();
            samples.push(Sample {
                ts_ns,
                mtp_ns,
                motion: DeviceMotion {
                    pose: Pose {
                        orientation: Quat::from_rotation_x(theta),
                        position: Vec3::new(0.0, 1.0, 0.0),
                    },
                    linear_velocity: Vec3::ZERO,
                    angular_velocity: Vec3::new(dtheta, 0.0, 0.0),
                },
            });
        }

        let prepared = prepare_hand(&samples, None);
        assert!(prepared.len() > 700);

        let linear = evaluate(
            &prepared,
            Params {
                scale: 1.0,
                max_ms: 100,
                damping: 0.0,
            },
        );
        let damped = evaluate(
            &prepared,
            Params {
                scale: 0.70,
                max_ms: 35,
                damping: 0.80,
            },
        );

        assert!(
            damped.active_rms_cm < linear.active_rms_cm,
            "expected damped RMS ({:.2} cm) < linear RMS ({:.2} cm)",
            damped.active_rms_cm,
            linear.active_rms_cm
        );
        assert!(
            damped.reversal_overshoot_cm < linear.reversal_overshoot_cm,
            "expected damped overshoot ({:.2} cm) < linear overshoot ({:.2} cm)",
            damped.reversal_overshoot_cm,
            linear.reversal_overshoot_cm
        );

        // Velocity probe check on exact analytic sinusoid should show gain ~1.00.
        let (rms_err, gain, n) = diagnose_velocity_probe(&samples).unwrap();
        assert!(n > 500);
        assert!(
            rms_err < 0.3,
            "expected tiny analytic velocity error, got {rms_err}"
        );
        assert!((gain - 1.0).abs() < 0.02, "expected gain ~1.0, got {gain}");
    }
}
