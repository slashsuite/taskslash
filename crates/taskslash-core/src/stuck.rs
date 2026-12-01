//! When a running job is marked possibly stuck: it has printed nothing and used next to no CPU for
//! longer than its kind's threshold. The mark only reports; nothing acts on it.

use crate::Error;
use crate::protocol::Kind;
use std::env;
use std::time::Duration;

/// How long a job may be quiet before it is marked, by default, in minutes.
const DEFAULT_MIN: f64 = 10.0;
/// Below this CPU over the last 5 s, in threads, a job is using next to none.
pub const QUIET_CPU_THREADS: f64 = 0.02;

/// How long a job of each kind may be quiet before it is marked possibly stuck.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StuckAfter {
    default: Duration,
    /// An override per kind, in the order of `Kind::ALL`.
    by_kind: [Option<Duration>; Kind::ALL.len()],
}

impl Default for StuckAfter {
    fn default() -> Self {
        Self {
            default: Duration::from_secs_f64(DEFAULT_MIN * 60.0),
            by_kind: [None; Kind::ALL.len()],
        }
    }
}

impl StuckAfter {
    /// 10 minutes for every kind, or `TASKSLASH_STUCK_MIN` (minutes, fractions allowed), each kind
    /// overridden by `TASKSLASH_STUCK_MIN_<KIND>` (`_TEST`, `_TYPECHECK`, `_BUILD`, `_BROWSER`,
    /// `_COMMAND`).
    pub fn from_env() -> Result<Self, Error> {
        Self::from_vars(|name| env::var(name).ok())
    }

    /// As `from_env`, reading each variable through `var`.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let minutes = |name: &str| -> Result<Option<Duration>, Error> {
            let Some(text) = var(name).filter(|v| !v.is_empty()) else {
                return Ok(None);
            };
            text.parse::<f64>()
                .ok()
                .filter(|m| *m > 0.0)
                .and_then(|m| Duration::try_from_secs_f64(m * 60.0).ok())
                .map(Some)
                .ok_or_else(|| {
                    Error::usage(format!("{name}: {text} is not a number of minutes above 0"))
                })
        };
        let mut after = Self::default();
        if let Some(default) = minutes("TASKSLASH_STUCK_MIN")? {
            after.default = default;
        }
        for (slot, kind) in after.by_kind.iter_mut().zip(Kind::ALL) {
            *slot = minutes(&format!(
                "TASKSLASH_STUCK_MIN_{}",
                kind.as_str().to_uppercase()
            ))?;
        }
        Ok(after)
    }

    /// How long a job of `kind` may be quiet before it is marked.
    pub fn of(&self, kind: Kind) -> Duration {
        Kind::ALL
            .iter()
            .position(|k| *k == kind)
            .and_then(|at| self.by_kind[at])
            .unwrap_or(self.default)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn parse(vars: &[(&str, &str)]) -> Result<StuckAfter, Error> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        StuckAfter::from_vars(|name| vars.get(name).cloned())
    }

    #[test]
    fn the_default_is_ten_minutes_for_every_kind() {
        let after = parse(&[]).unwrap();
        for kind in Kind::ALL {
            assert_eq!(after.of(kind), Duration::from_mins(10));
        }
    }

    #[test]
    fn a_default_and_a_per_kind_override_parse() {
        let after = parse(&[
            ("TASKSLASH_STUCK_MIN", "0.5"),
            ("TASKSLASH_STUCK_MIN_BUILD", "30"),
        ])
        .unwrap();
        assert_eq!(after.of(Kind::Build), Duration::from_mins(30));
        assert_eq!(after.of(Kind::Test), Duration::from_secs(30));
        assert_eq!(after.of(Kind::Command), Duration::from_secs(30));
    }

    #[test]
    fn a_bad_value_is_an_error_naming_the_variable() {
        let e = parse(&[("TASKSLASH_STUCK_MIN", "abc")]).unwrap_err();
        assert!(e.is_usage());
        assert_eq!(
            e.to_string(),
            "TASKSLASH_STUCK_MIN: abc is not a number of minutes above 0"
        );
        for bad in ["0", "-1", "inf", "NaN", "1e300"] {
            let e = parse(&[("TASKSLASH_STUCK_MIN_TEST", bad)]).unwrap_err();
            assert!(
                e.to_string().starts_with("TASKSLASH_STUCK_MIN_TEST: "),
                "{e}"
            );
        }
    }
}
