//! The agent skill: its commands parse and its files keep their shape

use std::fs;
use std::path::Path;

use clap::Parser;
use clap::error::ErrorKind;

use opi_protocol::ErrorAction;

use crate::commands::Cli;
use crate::exit_codes;

const SKILL: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/skill/opi");
const STEPS: [&str; 5] = [
    "## 1. Reproduce",
    "## 2. Evidence",
    "## 3. Cause",
    "## 4. Fix",
    "## 5. Prove",
];

/// Name and text of every markdown file in a folder
fn files(folder: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|extension| extension == "md") {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            found.push((name, fs::read_to_string(&path).unwrap()));
        }
    }
    assert!(!found.is_empty(), "{}", folder.display());
    found
}

fn main_file() -> String {
    fs::read_to_string(Path::new(SKILL).join("SKILL.md")).unwrap()
}

fn recipes() -> Vec<(String, String)> {
    files(&Path::new(SKILL).join("recipes"))
}

/// Line number and text of each line inside a code block
fn code_lines(text: &str) -> Vec<(usize, &str)> {
    let mut inside = false;
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.starts_with("```") {
            inside = !inside;
        } else if inside {
            found.push((index + 1, line));
        }
    }
    assert!(!inside, "a code block has no end");
    found
}

/// Words of a command line, a value in <> stands for an address
fn words(line: &str) -> Vec<String> {
    line.split('"')
        .enumerate()
        .flat_map(|(part, text)| match part % 2 {
            0 => text.split_whitespace().map(str::to_owned).collect(),
            _ => vec![text.to_owned()],
        })
        .map(|word| {
            if word.starts_with('<') && word.ends_with('>') {
                "0x1000".to_owned()
            } else {
                word
            }
        })
        .collect()
}

#[test]
fn every_command_in_the_skill_parses() {
    for (name, text) in files(Path::new(SKILL)).into_iter().chain(recipes()) {
        let lines = code_lines(&text);
        assert!(!lines.is_empty(), "{name}");
        for (number, line) in lines {
            assert!(line.starts_with("opi "), "{name}:{number}: {line}");
            if let Err(error) = Cli::try_parse_from(words(line)) {
                let version = line == "opi --version" && error.kind() == ErrorKind::DisplayVersion;
                assert!(version, "{name}:{number}: {line}: {error}");
            }
        }
    }
}

/// A sentence may leave out the values of a command, but not name a command or flag that opi does not have
#[test]
fn every_command_named_in_a_sentence_exists() {
    let mut seen = 0;
    for (name, text) in files(Path::new(SKILL)).into_iter().chain(recipes()) {
        for line in text.lines().filter(|line| !line.starts_with("```")) {
            for command in line.split('`').skip(1).step_by(2) {
                if !command.starts_with("opi ") {
                    continue;
                }
                seen += 1;
                if let Err(error) = Cli::try_parse_from(words(command)) {
                    let unknown = [ErrorKind::InvalidSubcommand, ErrorKind::UnknownArgument];
                    assert!(
                        !unknown.contains(&error.kind()),
                        "{name}: {command}: {error}"
                    );
                }
            }
        }
    }
    assert!(seen > 0);
}

/// First cell of each row of the table under this header
fn first_cells<'a>(text: &'a str, header: &str) -> Vec<&'a str> {
    text.split_once(header)
        .unwrap()
        .1
        .lines()
        .skip(2)
        .map_while(|line| line.strip_prefix("| ")?.split(" |").next())
        .collect()
}

#[test]
fn the_tables_list_the_exit_codes_and_actions_opi_has() {
    let text = main_file();
    // 0 is no failure, and 12 stands in the text
    let codes: Vec<String> = exit_codes::TABLE
        .iter()
        .map(|(exit, _, _)| exit.code().to_string())
        .filter(|code| code != "0" && code != "12")
        .collect();
    assert_eq!(first_cells(&text, "| Exit | Meaning |"), codes);
    let actions = first_cells(&text, "| `action` | Do this |");
    assert!(!actions.is_empty());
    for action in actions {
        let name = action.trim_matches('`');
        assert!(
            serde_json::from_value::<ErrorAction>(name.into()).is_ok(),
            "{name}"
        );
    }
}

#[test]
fn the_skill_names_itself_links_its_recipes_and_stays_short() {
    let text = main_file();
    let (front, body) = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .unwrap();
    let members: Vec<(&str, &str)> = front
        .lines()
        .map(|line| line.split_once(": ").unwrap())
        .collect();
    let [("name", "opi"), ("description", description)] = members[..] else {
        panic!("{front}");
    };
    assert!((1..=1024).contains(&description.chars().count()));
    // A plain YAML value cannot hold either
    assert!(!description.contains(": ") && !description.contains(" #"));
    assert!(body.split_whitespace().count() <= 2500);
    for (name, text) in recipes() {
        assert!(body.contains(&format!("](recipes/{name})")), "{name}");
        assert!(text.split_whitespace().count() <= 600, "{name}");
    }
}

#[test]
fn the_skill_names_no_tool_of_the_mcp_server() {
    for (name, text) in files(Path::new(SKILL)).into_iter().chain(recipes()) {
        assert!(!text.contains("opi_"), "{name}");
    }
}

#[test]
fn a_recipe_goes_from_reproduce_to_prove_and_proves_with_a_command() {
    for (name, text) in recipes() {
        let headings: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("## "))
            .collect();
        assert_eq!(headings, STEPS, "{name}");
        let prove = text.split_once(STEPS[4]).unwrap().1;
        assert!(!code_lines(prove).is_empty(), "{name}");
    }
}
