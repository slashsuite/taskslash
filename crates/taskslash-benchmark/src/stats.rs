//! The statistics a benchmark reports: the median and quartiles of a side's calm runs, and a
//! two-sided Mann-Whitney U test between two sides.

/// The median and the first and third quartiles of a set of values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spread {
    pub median: f64,
    pub q1: f64,
    pub q3: f64,
}

impl Spread {
    /// The spread of `values`, or `None` when there are none. Quartiles interpolate linearly
    /// between the two nearest ranks (numpy's default, Hyndman and Fan type 7).
    pub fn of(values: &[f64]) -> Option<Self> {
        if values.is_empty() {
            return None;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        Some(Self {
            median: quantile(&sorted, 0.5),
            q1: quantile(&sorted, 0.25),
            q3: quantile(&sorted, 0.75),
        })
    }
}

/// The `q` quantile of `sorted` (ascending, not empty).
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let h = (sorted.len() - 1) as f64 * q;
    let below = h.floor();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "h is in 0..len, so its floor is a valid index"
    )]
    let i = below as usize;
    match sorted.get(i + 1) {
        Some(next) => sorted[i] + (h - below) * (next - sorted[i]),
        None => sorted[i],
    }
}

/// The result of a Mann-Whitney U test of `a` against `b`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MannWhitney {
    /// U for `a`: how many of the (a, b) pairs have a above b, a tie counting one half.
    pub u: f64,
    /// The two-sided p-value.
    pub p: f64,
}

/// A two-sided Mann-Whitney U test, by the normal approximation with the tie correction and the
/// continuity correction (what scipy's `mannwhitneyu(a, b, method="asymptotic")` computes). When
/// every value is tied the test has nothing to say, and `p` is 1.
pub fn mann_whitney(a: &[f64], b: &[f64]) -> MannWhitney {
    let (n1, n2) = (a.len() as f64, b.len() as f64);
    let total = n1 + n2;
    let mut all: Vec<(f64, bool)> = a
        .iter()
        .map(|&v| (v, true))
        .chain(b.iter().map(|&v| (v, false)))
        .collect();
    all.sort_by(|x, y| x.0.total_cmp(&y.0));

    // Ranks from 1, a run of ties sharing the mean of the ranks it spans.
    let mut rank_sum_a = 0.0;
    let mut tie_term = 0.0;
    let mut start = 0;
    while start < all.len() {
        let mut end = start + 1;
        while end < all.len() && all[end].0.total_cmp(&all[start].0).is_eq() {
            end += 1;
        }
        let rank = (start + end + 1) as f64 / 2.0;
        let in_a = all[start..end].iter().filter(|(_, from_a)| *from_a).count();
        rank_sum_a += rank * in_a as f64;
        let tied = (end - start) as f64;
        tie_term += tied * tied * tied - tied;
        start = end;
    }

    let u = rank_sum_a - n1 * (n1 + 1.0) / 2.0;
    let mean = n1 * n2 / 2.0;
    let variance = n1 * n2 / 12.0 * ((total + 1.0) - tie_term / (total * (total - 1.0)));
    if variance.is_nan() || variance <= 0.0 {
        return MannWhitney { u, p: 1.0 };
    }
    let z_score = ((u - mean).abs() - 0.5).max(0.0) / variance.sqrt();
    MannWhitney {
        u,
        p: erfc(z_score / std::f64::consts::SQRT_2).min(1.0),
    }
}

/// The complementary error function for `x >= 0`, by the Chebyshev fit in Numerical Recipes
/// (2nd ed., section 6.2, `erfcc`): fractional error under 1.2e-7 everywhere.
fn erfc(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.5 * x);
    let poly = -1.265_512_23
        + t * (1.000_023_68
            + t * (0.374_091_96
                + t * (0.096_784_18
                    + t * (-0.186_288_06
                        + t * (0.278_868_07
                            + t * (-1.135_203_98
                                + t * (1.488_515_87 + t * (-0.822_152_23 + t * 0.170_872_77))))))));
    t * (-x * x + poly).exp()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-6, "got {got}, want {want}");
    }

    #[test]
    fn erfc_matches_known_values() {
        // erfc(0) = 1, erfc(1) = 0.157299207050285, erfc(2) = 0.004677734981047 (Abramowitz and
        // Stegun, table 7.1).
        close(erfc(0.0), 1.0);
        close(erfc(1.0), 0.157_299_207_050_285);
        close(erfc(2.0), 0.004_677_734_981_047);
    }

    #[test]
    fn separate_samples_worked_by_hand() {
        // a = 1 2 3, b = 4 5 6: a holds ranks 1 to 3, so R = 6 and U = 6 - 3*4/2 = 0. The mean of U
        // is 9/2 and its variance 3*3/12 * 7 = 5.25, so z = (4.5 - 0.5) / sqrt(5.25) = 1.745743 and
        // p = erfc(z / sqrt 2) = 0.080856. scipy 1.18.1 gives 0.08085559837005224.
        let result = mann_whitney(&[1.0, 2.0, 3.0], &[4.0, 5.0, 6.0]);
        close(result.u, 0.0);
        close(result.p, 0.080_855_598_370_052_24);
        // The test is two-sided: the other way round gives the same p, and U = n1*n2 - 0.
        let back = mann_whitney(&[4.0, 5.0, 6.0], &[1.0, 2.0, 3.0]);
        close(back.u, 9.0);
        close(back.p, result.p);
    }

    #[test]
    fn matches_the_scipy_documentation_example() {
        // scipy.stats.mannwhitneyu's documented example (ages of males against females), with
        // method="asymptotic": statistic 17.0, pvalue 0.11134688653314041 (checked on scipy 1.18.1).
        let result = mann_whitney(&[19.0, 22.0, 16.0, 29.0, 24.0], &[20.0, 11.0, 17.0, 12.0]);
        close(result.u, 17.0);
        close(result.p, 0.111_346_886_533_140_41);
    }

    #[test]
    fn ties_take_the_tie_correction() {
        // 0.203 appears three times and 0.205 and 0.210 twice each, across both samples.
        // scipy 1.18.1, mannwhitneyu(a, b, method="asymptotic"): statistic 5.0, pvalue
        // 0.025564506216279086.
        let a = [0.201, 0.203, 0.203, 0.205, 0.210, 0.199, 0.202];
        let b = [0.205, 0.210, 0.215, 0.203, 0.220, 0.230];
        let result = mann_whitney(&a, &b);
        close(result.u, 5.0);
        close(result.p, 0.025_564_506_216_279_086);
    }

    #[test]
    fn identical_samples_say_nothing() {
        let same = [0.2; 10];
        let result = mann_whitney(&same, &same);
        close(result.u, 50.0);
        close(result.p, 1.0);
    }

    #[test]
    fn spread_interpolates_between_ranks() {
        assert_eq!(Spread::of(&[]), None);
        let one = Spread::of(&[3.0]).unwrap();
        assert_eq!((one.median, one.q1, one.q3), (3.0, 3.0, 3.0));
        // numpy.percentile([1, 2, 3, 4], [25, 50, 75]) = 1.75, 2.5, 3.25.
        let four = Spread::of(&[4.0, 1.0, 3.0, 2.0]).unwrap();
        close(four.q1, 1.75);
        close(four.median, 2.5);
        close(four.q3, 3.25);
        let five = Spread::of(&[5.0, 1.0, 4.0, 2.0, 3.0]).unwrap();
        assert_eq!((five.median, five.q1, five.q3), (3.0, 2.0, 4.0));
    }
}
