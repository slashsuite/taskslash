//! Replacing known byte strings in a stream that arrives in pieces.

const REDACTED: &[u8] = b"[redacted]";

/// Replaces each occurrence of a secret, the leftmost first and the longest there. It holds back
/// only bytes that could still be the start of one.
pub struct Redactor {
    /// Longest first.
    secrets: Vec<Vec<u8>>,
    /// Whether a secret starts with each byte.
    starts: [bool; 256],
    held: Vec<u8>,
}

impl Redactor {
    pub fn new(mut secrets: Vec<Vec<u8>>) -> Self {
        secrets.retain(|secret| !secret.is_empty());
        secrets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        secrets.dedup();
        let mut starts = [false; 256];
        for secret in &secrets {
            starts[usize::from(secret[0])] = true;
        }
        Self {
            secrets,
            starts,
            held: Vec::new(),
        }
    }

    /// Takes the next `input` and puts what is settled into `out`.
    pub fn add(&mut self, input: &[u8], out: &mut Vec<u8>) {
        self.held.extend_from_slice(input);
        self.settle(false, out);
    }

    /// The input has ended: what was held back can no longer grow into a longer secret.
    pub fn end(&mut self, out: &mut Vec<u8>) {
        self.settle(true, out);
    }

    fn settle(&mut self, ended: bool, out: &mut Vec<u8>) {
        let mut at = 0;
        while at < self.held.len() {
            let rest = &self.held[at..];
            if !self.starts[usize::from(rest[0])] {
                out.push(rest[0]);
                at += 1;
                continue;
            }
            // Longest first, so a secret that may still come whole is waited for before a
            // shorter one that is already there is taken.
            let hit = self
                .secrets
                .iter()
                .find(|s| rest.starts_with(s) || (!ended && s.starts_with(rest)));
            match hit {
                Some(secret) if secret.len() <= rest.len() => {
                    out.extend_from_slice(REDACTED);
                    at += secret.len();
                }
                Some(_) => break,
                None => {
                    out.push(rest[0]);
                    at += 1;
                }
            }
        }
        self.held.drain(..at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(secrets: &[&str], pieces: &[&[u8]]) -> String {
        let mut redactor = Redactor::new(secrets.iter().map(|s| s.as_bytes().to_vec()).collect());
        let mut out = Vec::new();
        for piece in pieces {
            redactor.add(piece, &mut out);
        }
        redactor.end(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn an_input_cut_anywhere_comes_out_as_it_does_uncut() {
        let cases: [(&[&str], &str, &str); 6] = [
            // Overlapping: the leftmost wins.
            (
                &["abcd", "cdef"],
                "xabcdefx cdef",
                "x[redacted]efx [redacted]",
            ),
            // A shared start: the longest that is there wins, and a false start is let go.
            (
                &["tokenone", "tokentwo"],
                "tokentokentwo tokenon",
                "token[redacted] tokenon",
            ),
            // One the start of another.
            (
                &["abc", "abcdef"],
                "abcdef abcdex abc",
                "[redacted] [redacted]dex [redacted]",
            ),
            // One inside another, alone and after a false start of the outer one.
            (&["xabcx", "abc"], "xabcx xabcy", "[redacted] x[redacted]y"),
            // Repeating bytes.
            (&["aab", "aaaa"], "aaab aaaaab", "a[redacted] [redacted]ab"),
            (&[], "nothing to hide", "nothing to hide"),
        ];
        for (secrets, input, expected) in cases {
            let input = input.as_bytes();
            assert_eq!(redact(secrets, &[input]), expected);
            for at in 0..=input.len() {
                let (a, b) = input.split_at(at);
                assert_eq!(redact(secrets, &[a, b]), expected, "cut at {at}");
            }
            let bytes: Vec<&[u8]> = input.chunks(1).collect();
            assert_eq!(redact(secrets, &bytes), expected, "byte by byte");
        }
    }

    #[test]
    fn only_a_possible_start_is_held_back() {
        let mut redactor = Redactor::new(vec![b"hunter22".to_vec()]);
        let mut out = Vec::new();
        redactor.add(b"Password: hunt", &mut out);
        assert_eq!(out, b"Password: ");
        redactor.add(b"ing", &mut out);
        assert_eq!(out, b"Password: hunting");
    }
}
