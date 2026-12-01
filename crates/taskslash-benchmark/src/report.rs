//! What a benchmark prints: a table and verdict lines, or one JSON object.

use crate::run::{Sample, Tally};
use crate::stats::{Spread, mann_whitney};
use serde_json::{Value, json};

/// Below this p a difference is real.
const ALPHA: f64 = 0.05;

/// One side's figures over its calm runs.
#[derive(Debug, Clone)]
pub struct SideReport {
    pub label: String,
    pub runs: usize,
    pub dropped: usize,
    pub wall_s: Option<Spread>,
    pub cpu_s: Option<Spread>,
    pub peak_mib: Option<Spread>,
}

impl SideReport {
    pub fn new(label: &str, tally: &Tally) -> Self {
        let of = |f: fn(&Sample) -> f64| Spread::of(&tally.calm.iter().map(f).collect::<Vec<_>>());
        Self {
            label: label.to_owned(),
            runs: tally.calm.len(),
            dropped: tally.dropped,
            wall_s: of(|s| s.wall_s),
            cpu_s: of(|s| s.cpu_s),
            peak_mib: of(|s| s.peak_mib),
        }
    }
}

/// The verdict on wall time of side `b` against side `a`.
#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub a: String,
    pub b: String,
    pub p: f64,
    /// The side with the lower median.
    pub faster: String,
    /// The difference of the medians over `a`'s median, in percent; `None` when `a`'s is 0.
    pub by_pct: Option<f64>,
    /// p is under 0.05 and the medians differ.
    pub real: bool,
}

impl Comparison {
    /// `b` against `a` by their calm wall times.
    pub fn of(a: (&str, &[f64]), b: (&str, &[f64])) -> Option<Self> {
        let (median_a, median_b) = (Spread::of(a.1)?.median, Spread::of(b.1)?.median);
        let p = mann_whitney(a.1, b.1).p;
        Some(Self {
            a: a.0.to_owned(),
            b: b.0.to_owned(),
            p,
            faster: if median_b < median_a { b.0 } else { a.0 }.to_owned(),
            by_pct: (median_a > 0.0).then(|| (median_a - median_b).abs() / median_a * 100.0),
            real: p < ALPHA && median_a.total_cmp(&median_b).is_ne(),
        })
    }

    /// `B is faster than A by 12.3% (p=0.004)`, or `no real difference between A and B (p=0.41)`.
    pub fn line(&self) -> String {
        let p = p_text(self.p);
        if !self.real {
            return format!("no real difference between {} and {} ({p})", self.a, self.b);
        }
        let way = if self.faster == self.b {
            "faster"
        } else {
            "slower"
        };
        match self.by_pct {
            Some(pct) => format!("{} is {way} than {} by {pct:.1}% ({p})", self.b, self.a),
            None => format!("{} is {way} than {} ({p})", self.b, self.a),
        }
    }
}

fn p_text(p: f64) -> String {
    if p < 0.001 {
        return "p<0.001".to_owned();
    }
    let text = format!("{p:.3}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("p={text}")
}

/// Every side after the first against the first, when each has calm runs.
pub fn compare(labels: &[String], tallies: &[Tally]) -> Vec<Comparison> {
    let walls: Vec<Vec<f64>> = tallies
        .iter()
        .map(|t| t.calm.iter().map(|s| s.wall_s).collect())
        .collect();
    (1..labels.len())
        .filter_map(|i| Comparison::of((&labels[0], &walls[0]), (&labels[i], &walls[i])))
        .collect()
}

/// The table, one row per side, then a blank line and one verdict line per comparison.
pub fn table(sides: &[SideReport], comparisons: &[Comparison]) -> String {
    let spread = |s: Option<Spread>, decimals: usize| {
        s.map_or_else(
            || "-".to_owned(),
            |s| {
                format!(
                    "{:.d$} ({:.d$}..{:.d$})",
                    s.median,
                    s.q1,
                    s.q3,
                    d = decimals
                )
            },
        )
    };
    let mut rows = vec![[
        "side".to_owned(),
        "runs".to_owned(),
        "dropped".to_owned(),
        "wall s (q1..q3)".to_owned(),
        "cpu s (q1..q3)".to_owned(),
        "peak MiB (q1..q3)".to_owned(),
    ]];
    for side in sides {
        rows.push([
            side.label.clone(),
            side.runs.to_string(),
            side.dropped.to_string(),
            spread(side.wall_s, 3),
            spread(side.cpu_s, 3),
            spread(side.peak_mib, 1),
        ]);
    }
    let widths: Vec<usize> = (0..6)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    let mut out = String::new();
    for row in &rows {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c, cell)| match c {
                // The label left, the counts right, the figures left again.
                0 | 3..=5 => format!("{cell:<w$}", w = widths[c]),
                _ => format!("{cell:>w$}", w = widths[c]),
            })
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    if !comparisons.is_empty() {
        out.push('\n');
        for comparison in comparisons {
            out.push_str(&comparison.line());
            out.push('\n');
        }
    }
    out
}

/// `{"sides": [...], "comparisons": [...]}` on one line.
pub fn json(sides: &[SideReport], comparisons: &[Comparison]) -> String {
    let spread = |s: Option<Spread>, decimals: i32| match s {
        Some(s) => json!({
            "median": round(s.median, decimals),
            "q1": round(s.q1, decimals),
            "q3": round(s.q3, decimals),
        }),
        None => Value::Null,
    };
    let value = json!({
        "sides": sides.iter().map(|s| json!({
            "label": s.label,
            "runs": s.runs,
            "dropped": s.dropped,
            "wall_s": spread(s.wall_s, 3),
            "cpu_s": spread(s.cpu_s, 3),
            "peak_mib": spread(s.peak_mib, 1),
        })).collect::<Vec<_>>(),
        "comparisons": comparisons.iter().map(|c| json!({
            "a": c.a,
            "b": c.b,
            "p": c.p,
            "faster": c.faster,
            "by_pct": c.by_pct.map(|pct| round(pct, 1)),
            "real": c.real,
        })).collect::<Vec<_>>(),
    });
    format!("{value}\n")
}

fn round(value: f64, decimals: i32) -> f64 {
    let scale = 10f64.powi(decimals);
    (value * scale).round() / scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_medians_are_never_a_real_difference() {
        let a = [0.2, 0.2, 0.2, 0.2, 0.2, 0.2, 0.3, 0.3, 0.3, 0.3];
        let b = [0.2; 10];
        let c = Comparison::of(("A", &a), ("B", &b)).unwrap();
        assert!(c.p < 0.05, "{}", c.p);
        assert!(!c.real, "{}", c.line());
        assert_eq!(c.line(), "no real difference between A and B (p=0.034)");
    }

    #[test]
    fn verdict_lines() {
        let a = [0.20, 0.21, 0.20, 0.22, 0.20];
        let b = [0.30, 0.31, 0.30, 0.30, 0.32];
        let slower = Comparison::of(("A", &a), ("B", &b)).unwrap();
        assert!(slower.real);
        assert_eq!(slower.faster, "A");
        assert_eq!(slower.line(), "B is slower than A by 50.0% (p=0.01)");
        let faster = Comparison::of(("A", &b), ("B", &a)).unwrap();
        assert_eq!(faster.line(), "B is faster than A by 33.3% (p=0.01)");
        let same = Comparison::of(("A", &a), ("B", &a)).unwrap();
        assert!(!same.real);
        assert_eq!(same.line(), "no real difference between A and B (p=1)");
    }

    #[test]
    fn small_p_reads_as_a_bound() {
        assert_eq!(p_text(0.000_02), "p<0.001");
        assert_eq!(p_text(0.004_2), "p=0.004");
        assert_eq!(p_text(0.41), "p=0.41");
    }
}
