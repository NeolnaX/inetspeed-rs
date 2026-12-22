use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct LatencySummary {
    pub status: String,
    pub samples: usize,
    pub failures: usize,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub jitter_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LatencySummary {
    pub fn from_samples(samples_ms: &[f64], failures: usize) -> Self {
        if samples_ms.is_empty() {
            return Self {
                status: "unavailable".to_string(),
                samples: 0,
                failures,
                error: Some("no latency samples collected".to_string()),
                ..Default::default()
            };
        }

        let mut sorted = samples_ms.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));

        let n = sorted.len();
        let min_ms = sorted[0];
        let max_ms = sorted[n - 1];
        let sum: f64 = sorted.iter().sum();
        let avg_ms = sum / (n as f64);

        let median_ms = if n % 2 == 1 {
            sorted[n / 2]
        } else {
            (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
        };

        let p95_idx = (((n as f64) * 0.95).ceil() as usize).saturating_sub(1).min(n - 1);
        let p95_ms = sorted[p95_idx];

        // RFC 3550-style mean absolute delta between consecutive samples
        let jitter_ms = if samples_ms.len() >= 2 {
            let delta_sum: f64 = samples_ms
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .sum();
            delta_sum / ((samples_ms.len() - 1) as f64)
        } else {
            0.0
        };

        Self {
            status: "ok".to_string(),
            samples: n,
            failures,
            min_ms: round2(min_ms),
            avg_ms: round2(avg_ms),
            median_ms: round2(median_ms),
            p95_ms: round2(p95_ms),
            max_ms: round2(max_ms),
            jitter_ms: round2(jitter_ms),
            error: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BufferbloatGrade {
    pub grade: String,
    pub idle_median_ms: f64,
    pub dl_delta_ms: Option<f64>,
    pub ul_delta_ms: Option<f64>,
    pub max_delta_ms: f64,
}

/// Computes Waveform-style Bufferbloat grade from latency inflation under load.
pub fn compute_bufferbloat_grade(
    idle: &LatencySummary,
    dl_loaded: Option<&LatencySummary>,
    ul_loaded: Option<&LatencySummary>,
) -> Option<BufferbloatGrade> {
    if idle.status != "ok" {
        return None;
    }
    let dl_delta = dl_loaded
        .filter(|l| l.status == "ok")
        .map(|l| (l.median_ms - idle.median_ms).max(0.0));
    let ul_delta = ul_loaded
        .filter(|l| l.status == "ok")
        .map(|l| (l.median_ms - idle.median_ms).max(0.0));

    let max_delta = match (dl_delta, ul_delta) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };

    let grade = if max_delta < 5.0 {
        "A+"
    } else if max_delta < 30.0 {
        "A"
    } else if max_delta < 60.0 {
        "B"
    } else if max_delta < 200.0 {
        "C"
    } else if max_delta < 400.0 {
        "D"
    } else {
        "F"
    };

    Some(BufferbloatGrade {
        grade: grade.to_string(),
        idle_median_ms: round2(idle.median_ms),
        dl_delta_ms: dl_delta.map(round2),
        ul_delta_ms: ul_delta.map(round2),
        max_delta_ms: round2(max_delta),
    })
}

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn bytes_to_mbps(bytes: u64, duration_secs: f64) -> f64 {
    if duration_secs <= 0.0 || !duration_secs.is_finite() {
        return 0.0;
    }
    ((bytes as f64) * 8.0) / (duration_secs * 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_summary_stats_are_exact() {
        let s = LatencySummary::from_samples(&[10.0, 20.0, 30.0, 40.0, 100.0], 1);
        assert_eq!(s.status, "ok");
        assert_eq!(s.samples, 5);
        assert_eq!(s.failures, 1);
        assert_eq!(s.min_ms, 10.0);
        assert_eq!(s.median_ms, 30.0);
        assert_eq!(s.avg_ms, 40.0);
        assert_eq!(s.max_ms, 100.0);
        assert_eq!(s.p95_ms, 100.0);
        // Deltas: 10, 10, 10, 60 -> avg 22.5
        assert_eq!(s.jitter_ms, 22.5);
    }

    #[test]
    fn bufferbloat_grading_thresholds() {
        let idle = LatencySummary::from_samples(&[20.0, 20.0, 20.0], 0);
        let dl_a_plus = LatencySummary::from_samples(&[23.0, 23.0], 0);
        let dl_a = LatencySummary::from_samples(&[38.0, 38.0], 0);
        let dl_c = LatencySummary::from_samples(&[150.0, 150.0], 0);

        assert_eq!(
            compute_bufferbloat_grade(&idle, Some(&dl_a_plus), None)
                .unwrap()
                .grade,
            "A+"
        );
        assert_eq!(
            compute_bufferbloat_grade(&idle, Some(&dl_a), None)
                .unwrap()
                .grade,
            "A"
        );
        assert_eq!(
            compute_bufferbloat_grade(&idle, Some(&dl_c), None)
                .unwrap()
                .grade,
            "C"
        );
    }
}
