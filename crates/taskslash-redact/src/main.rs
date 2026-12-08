//! `taskslash-filter-redact`, the filter plugin `TASKSLASH_FILTER=redact` runs: copies stdin to
//! stdout with every secret it knows replaced by `[redacted]`.
//!
//! A secret is a known value, never a pattern: the value of each environment variable whose name
//! ends like a secret's (`SUFFIXES`) and of each one named in `TASKSLASH_REDACT`.

mod redactor;

use redactor::Redactor;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::process::ExitCode;

/// How the name of a variable that holds a secret ends, in any case.
const SUFFIXES: [&str; 7] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIALS",
    "KEY",
];
/// The shortest value taken for a secret by its variable's name alone, in bytes.
const SHORTEST: usize = 8;

/// The secrets in `vars`; `named` is the value of `TASKSLASH_REDACT`. A value's lines count as
/// separate secrets, because a terminal turns `\n` into `\r\n`.
fn secrets(vars: impl Iterator<Item = (OsString, OsString)>, named: &[u8]) -> Vec<Vec<u8>> {
    let named: Vec<&[u8]> = named
        .split(|&b| b == b',')
        .map(<[u8]>::trim_ascii)
        .collect();
    let mut secrets = Vec::new();
    for (name, value) in vars {
        let name = name.as_bytes();
        let shortest = if named.contains(&name) {
            1
        } else if SUFFIXES.iter().any(|suffix| ends_with(name, suffix)) {
            SHORTEST
        } else {
            continue;
        };
        let lines = value.as_bytes().split(|b| matches!(b, b'\r' | b'\n'));
        secrets.extend(lines.filter(|l| l.len() >= shortest).map(<[u8]>::to_vec));
    }
    secrets
}

fn ends_with(name: &[u8], suffix: &str) -> bool {
    name.len()
        .checked_sub(suffix.len())
        .is_some_and(|at| name[at..].eq_ignore_ascii_case(suffix.as_bytes()))
}

/// Writes after every read, so a prompt or a progress bar shows at once.
fn copy(mut redactor: Redactor) -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    loop {
        let n = match stdin.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            read => read?,
        };
        out.clear();
        if n == 0 {
            redactor.end(&mut out);
        } else {
            redactor.add(&buf[..n], &mut out);
        }
        stdout.write_all(&out)?;
        stdout.flush()?;
        if n == 0 {
            return Ok(());
        }
    }
}

fn main() -> ExitCode {
    let named = std::env::var_os("TASKSLASH_REDACT").unwrap_or_default();
    let secrets = secrets(std::env::vars_os(), named.as_bytes());
    match copy(Redactor::new(secrets)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("taskslash-filter-redact: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(vars: &[(&str, &str)], named: &str) -> Vec<String> {
        let vars = vars.iter().map(|&(n, v)| (n.into(), v.into()));
        secrets(vars, named.as_bytes())
            .into_iter()
            .map(|s| String::from_utf8(s).unwrap())
            .collect()
    }

    #[test]
    fn a_secret_is_known_by_the_end_of_its_variables_name_and_8_bytes() {
        for suffix in SUFFIXES {
            let name = format!("my_{}", suffix.to_lowercase());
            assert_eq!(found(&[(&name, "12345678")], ""), ["12345678"], "{name}");
            assert_eq!(found(&[(&name, "1234567")], ""), [""; 0], "{name}");
        }
        assert_eq!(found(&[("KEY", "12345678")], ""), ["12345678"]);
        assert_eq!(
            found(&[("KEYS", "12345678"), ("EY", "12345678")], ""),
            [""; 0]
        );
    }

    #[test]
    fn a_named_variable_counts_at_any_length_but_empty() {
        let vars = [
            ("PIN", "42"),
            ("EMPTY", ""),
            ("OTHER", "12345678"),
            ("A_KEY", "7"),
        ];
        assert_eq!(found(&vars, "PIN, EMPTY,UNSET,A_KEY,"), ["42", "7"]);
    }

    #[test]
    fn a_value_with_line_breaks_counts_as_its_lines() {
        let value = "-----BEGIN-----\r\nshort\nlong enough\n";
        assert_eq!(
            found(&[("A_KEY", value)], ""),
            ["-----BEGIN-----", "long enough"]
        );
        assert_eq!(
            found(&[("CERT", value)], "CERT"),
            ["-----BEGIN-----", "short", "long enough"]
        );
    }
}
