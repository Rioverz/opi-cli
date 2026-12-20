//! ELF symbol lookup, never contacts an opi-hub

mod common;

use std::path::Path;
use std::process::Output;

use common::hub::stdout;
use common::{CLOSED, document, opi, temp_dir};
use opi_symbols::test_elf::TestElf;
use serde_json::json;

/// ELF symbol binding and types packed into the info byte
const STB_GLOBAL: u8 = 1;
const STT_OBJECT: u8 = 1;
const STT_FUNC: u8 = 2;
/// Section index of the builder text section
const TEXT: u16 = 1;

/// Thumb function and object at the bench addresses
fn bench_bytes() -> Vec<u8> {
    TestElf::new()
        .symbol("f", 0x0800_012d, 424, (STB_GLOBAL << 4) | STT_FUNC, TEXT)
        .symbol(
            "tick_count",
            0x2000_0158,
            4,
            (STB_GLOBAL << 4) | STT_OBJECT,
            TEXT,
        )
        .bytes()
}

fn bench(dir: &Path) -> String {
    write(dir, "bench.elf", &bench_bytes())
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.to_str().unwrap().to_owned()
}

fn find(args: &[&str]) -> Output {
    let mut all = vec!["sym", "find"];
    all.extend_from_slice(args);
    opi(&all, &CLOSED)
}

fn find_json(args: &[&str]) -> Output {
    let mut all = vec!["--json", "sym", "find"];
    all.extend_from_slice(args);
    opi(&all, &CLOSED)
}

#[test]
fn a_name_prints_its_address_size_and_kind() {
    let dir = temp_dir();
    let elf = bench(dir.path());

    let output = find(&[&elf, "tick_count"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "tick_count  0x20000158  4 bytes  object\n");

    let output = find_json(&[&elf, "tick_count"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let expected = json!({"symbols": [
        {"name": "tick_count", "address": 0x2000_0158, "size": 4, "kind": "object"}
    ]});
    assert_eq!(document(&output)["result"], expected);
}

#[test]
fn an_address_prints_the_symbol_that_holds_it_and_the_offset() {
    let dir = temp_dir();
    let elf = bench(dir.path());

    let output = find(&[&elf, "0x0800012e"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "0x0800012e  f+0x2  (0x0800012c, 424 bytes, function)\n"
    );

    let output = find_json(&[&elf, "0x0800012e"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let expected = json!({"symbols": [
        {"name": "f", "address": 0x0800_012c, "size": 424, "kind": "function", "offset": 2}
    ]});
    assert_eq!(document(&output)["result"], expected);
}

#[test]
fn each_failure_exits_2_with_its_name() {
    let dir = temp_dir();
    let elf = bench(dir.path());
    let not_elf = write(dir.path(), "notes.txt", b"tick_count is not an ELF file\n");
    let stripped = write(
        dir.path(),
        "stripped.elf",
        &TestElf::new().without_symtab().bytes(),
    );
    let missing = dir.path().join("missing.elf");
    let missing = missing.to_str().unwrap();
    for (args, name) in [
        ([not_elf.as_str(), "f"], "not_elf"),
        ([stripped.as_str(), "f"], "no_symbol_table"),
        ([missing, "f"], "unreadable_file"),
        ([elf.as_str(), "nope"], "no_symbol"),
        ([elf.as_str(), "0x08000000"], "no_symbol"),
    ] {
        let output = find(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");

        let output = find_json(&args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(document(&output)["error"]["name"], name, "{args:?}");
    }
}

#[test]
fn opi_commands_lists_sym_find() {
    let output = opi(&["--json", "commands"], &CLOSED);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let commands = document(&output)["result"]["commands"].clone();
    let listed = commands
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["command"] == "opi sym find");
    assert!(listed, "{commands}");
}

#[test]
fn a_decimal_address_is_found_like_its_hex_form() {
    let dir = temp_dir();
    let elf = bench(dir.path());

    let hex = find(&[&elf, "0x0800012e"]);
    let decimal = find(&[&elf, "134218030"]);
    assert_eq!(decimal.status.code(), Some(0), "{decimal:?}");
    assert_eq!(stdout(&decimal), stdout(&hex));
}

#[test]
fn a_symbol_start_is_offset_zero_and_one_byte_is_1_bytes() {
    let dir = temp_dir();
    let elf = TestElf::new().symbol("flag", 0x2000_0200, 1, (STB_GLOBAL << 4) | STT_OBJECT, TEXT);
    let elf = write(dir.path(), "flag.elf", &elf.bytes());

    let output = find(&[&elf, "flag"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "flag  0x20000200  1 bytes  object\n");

    let output = find(&[&elf, "0x20000200"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout(&output),
        "0x20000200  flag+0x0  (0x20000200, 1 bytes, object)\n"
    );
}

#[test]
fn aliases_of_one_range_print_one_line_each() {
    let dir = temp_dir();
    let elf = TestElf::new()
        .symbol("f", 0x0800_012d, 424, (STB_GLOBAL << 4) | STT_FUNC, TEXT)
        .symbol(
            "f_alias",
            0x0800_012d,
            424,
            (STB_GLOBAL << 4) | STT_FUNC,
            TEXT,
        );
    let elf = write(dir.path(), "alias.elf", &elf.bytes());

    let output = find(&[&elf, "0x0800012e"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let mut lines: Vec<String> = stdout(&output).lines().map(str::to_owned).collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "0x0800012e  f+0x2  (0x0800012c, 424 bytes, function)",
            "0x0800012e  f_alias+0x2  (0x0800012c, 424 bytes, function)",
        ]
    );

    let output = find_json(&[&elf, "0x0800012e"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        document(&output)["result"]["symbols"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn read_failures_name_the_path_once_and_keep_the_cause() {
    let dir = temp_dir();
    let missing = dir.path().join("missing.elf");
    let missing = missing.to_str().unwrap();
    let output = find_json(&[missing, "f"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let message = document(&output)["error"]["message"].clone();
    let message = message.as_str().unwrap();
    assert!(
        message.starts_with(&format!("cannot read {missing}: ")),
        "{message}"
    );
    assert_eq!(message.matches(missing).count(), 1, "{message}");

    // Good ELF ident but the header is cut short
    let bytes = bench_bytes();
    let short = write(dir.path(), "short.elf", &bytes[..20]);
    let output = find_json(&[&short, "f"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "not_elf");
    let message = document(&output)["error"]["message"].clone();
    let message = message.as_str().unwrap();
    let prefix = format!("{short}: not an ELF file: ");
    assert!(message.starts_with(&prefix), "{message}");
    assert!(message.len() > prefix.len(), "{message}");
}

#[test]
fn an_address_past_32_bits_holds_no_symbol() {
    let dir = temp_dir();
    let elf = bench(dir.path());

    let output = find_json(&[&elf, "0x10800012e"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(document(&output)["error"]["name"], "no_symbol");
}
