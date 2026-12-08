//! The redactor as a filter: the real binary, its secrets in its environment.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

#[test]
fn an_unfinished_line_comes_out_before_the_input_ends() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_taskslash-filter-redact"))
        .env_clear()
        .env("DB_PASSWORD", "hunter2hunter2")
        .env("TASKSLASH_REDACT", "PIN")
        .env("PIN", "42")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdin.write_all(b"Password: ").unwrap();
    let mut prompt = [0u8; 10];
    stdout.read_exact(&mut prompt).unwrap();
    assert_eq!(&prompt, b"Password: ");
    stdin.write_all(b"hunter2hunter2, pin 42, hunter2").unwrap();
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "[redacted], pin [redacted], hunter2");
    assert!(child.wait().unwrap().success());
}
