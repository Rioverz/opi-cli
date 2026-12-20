//! Golden help tree of every command

mod common;

use std::fmt::Write;

use common::{CLOSED, golden, opi};
use opi_cli::commands::command_paths;

#[test]
fn the_help_tree_is_the_golden_one() {
    let mut paths: Vec<Vec<String>> = vec![Vec::new()];
    for path in command_paths() {
        let words: Vec<String> = path.split(' ').skip(1).map(str::to_owned).collect();
        for end in 1..=words.len() {
            let prefix = words[..end].to_vec();
            if !paths.contains(&prefix) {
                paths.push(prefix);
            }
        }
    }
    let mut text = String::new();
    for words in paths {
        let mut args: Vec<&str> = words.iter().map(String::as_str).collect();
        args.push("--help");
        let output = opi(&args, &[]);
        assert!(output.status.success(), "{args:?}");
        assert!(output.stderr.is_empty(), "{args:?}");
        // String write cannot fail
        let _ = writeln!(text, "$ opi {}", args.join(" "));
        text.push_str(
            &String::from_utf8(output.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
        );
        text.push('\n');
    }
    // Normalize Windows binary name, clap prints name given
    golden("tests/golden/help.txt", &text.replace("opi.exe", "opi"));
}

#[test]
fn a_usage_error_exits_2_with_nothing_on_stdout_even_with_json() {
    for args in [
        &["--json", "probe"][..],
        &["--json", "nosuch"][..],
        &["--json", "hub", "status", "--bogus"][..],
    ] {
        let output = opi(args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(!output.stderr.is_empty(), "{args:?}");
    }
}

/// Sole usage error line, same plain and JSON, exit 2
fn one_usage_line(args: &[&str]) -> String {
    let mut lines = Vec::new();
    for json in [false, true] {
        let args: Vec<&str> = json
            .then_some("--json")
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        let output = opi(&args, &[]);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let line = String::from_utf8(output.stderr).unwrap();
        assert!(
            line.starts_with("opi: error: ") && line.ends_with('\n') && line.lines().count() == 1,
            "{args:?}: {line:?}"
        );
        // No clap usage block or more-information line
        assert!(
            !line.contains("Usage:") && !line.contains("For more information"),
            "{args:?}: {line:?}"
        );
        lines.push(line);
    }
    // JSON flag leaves usage error line unchanged
    assert_eq!(lines[0], lines[1], "{args:?}");
    lines.remove(0)
}

#[test]
fn a_usage_error_is_one_line_even_with_json() {
    let line = one_usage_line(&["nosuch"]);
    assert!(
        line.contains("'nosuch'") && line.ends_with("; opi --help shows the usage\n"),
        "{line:?}"
    );
    let line = one_usage_line(&["hub", "status", "--bogus"]);
    assert!(
        line.contains("'--bogus'") && line.ends_with("; opi hub status --help shows the usage\n"),
        "{line:?}"
    );
    assert_eq!(
        one_usage_line(&["probe"]),
        "opi: error: opi probe needs a command; opi probe --help lists them\n"
    );
    assert_eq!(
        one_usage_line(&[]),
        "opi: error: opi needs a command; opi --help lists them\n"
    );
}

#[test]
fn old_flag_and_command_names_are_usage_errors() {
    for (args, refused) in [
        (&["--name", "x", "hub", "status"][..], "'--name'"),
        (
            &[
                "flash", "program", "x.bin", "--format", "raw", "--base", "0x0",
            ][..],
            "'--base'",
        ),
        (&["session", "info"][..], "'info'"),
    ] {
        let line = one_usage_line(args);
        assert!(line.contains(refused), "{args:?}: {line:?}");
    }
}

#[test]
fn a_usage_error_keeps_clap_s_tip() {
    let line = one_usage_line(&["hub", "statu"]);
    assert!(
        line.contains("'statu'") && line.contains("'status'"),
        "{line:?}"
    );
}

#[test]
fn opi_commands_lists_every_command_without_a_hub() {
    let paths = command_paths();
    assert!(paths.iter().any(|path| path == "opi commands"), "{paths:?}");
    let output = opi(&["commands"], &CLOSED);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let mut listed = Vec::new();
    let mut columns = Vec::new();
    for line in text.lines() {
        let path = line.split("  ").next().unwrap();
        let about = line[path.len()..].trim_start();
        assert!(!about.is_empty(), "{line:?}");
        columns.push(line.len() - about.len());
        listed.push((path.to_owned(), about.to_owned()));
    }
    let listed_paths: Vec<&String> = listed.iter().map(|(path, _)| path).collect();
    assert_eq!(listed_paths, paths.iter().collect::<Vec<_>>(), "{text}");
    columns.dedup();
    assert_eq!(columns.len(), 1, "the help column is not aligned: {text}");
    let output = opi(&["--json", "commands"], &CLOSED);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let document = common::document(&output);
    let entries: Vec<(String, String)> = document["result"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["command"].as_str().unwrap().to_owned(),
                entry["about"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(entries, listed);
}

const SHELLS: [&str; 4] = ["bash", "zsh", "fish", "powershell"];

#[test]
fn opi_completions_prints_a_script_for_each_shell_without_a_hub() {
    // Leaf command, no path continues it
    let leaf = "opi session watch";
    let paths = command_paths();
    assert!(paths.iter().any(|path| path == leaf), "{paths:?}");
    assert!(
        !paths
            .iter()
            .any(|path| path.starts_with(&format!("{leaf} "))),
        "{paths:?}"
    );
    for shell in SHELLS {
        let output = opi(&["completions", shell], &CLOSED);
        assert_eq!(output.status.code(), Some(0), "{shell}: {output:?}");
        assert!(output.stderr.is_empty(), "{shell}: {output:?}");
        let script = String::from_utf8(output.stdout).unwrap();
        assert!(!script.trim().is_empty(), "{shell}");
        // Script uses fixed name, never Windows file name
        assert!(
            script.contains("opi") && !script.contains("opi.exe"),
            "{shell}: {script}"
        );
        assert!(script.contains("watch"), "{shell}: {script}");
    }
}

#[test]
fn opi_completions_with_json_gives_the_shell_and_the_plain_script() {
    for shell in SHELLS {
        let plain = opi(&["completions", shell], &CLOSED);
        assert_eq!(plain.status.code(), Some(0), "{shell}: {plain:?}");
        let output = opi(&["--json", "completions", shell], &CLOSED);
        assert_eq!(output.status.code(), Some(0), "{shell}: {output:?}");
        let document = common::document(&output);
        assert_eq!(document["result"]["shell"], shell, "{document}");
        assert_eq!(
            document["result"]["script"].as_str(),
            Some(String::from_utf8(plain.stdout).unwrap().as_str()),
            "{shell}"
        );
    }
}

#[test]
fn opi_completions_for_an_unknown_shell_is_a_usage_error() {
    let line = one_usage_line(&["completions", "tcsh"]);
    assert!(line.contains("'tcsh'"), "{line:?}");
}
