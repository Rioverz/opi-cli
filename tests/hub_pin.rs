//! opi-hub crates all come from one opi-hub commit

// opi-mcp has the same pin test, change both together

const MANIFEST: &str = include_str!("../Cargo.toml");
const LOCK: &str = include_str!("../Cargo.lock");

/// Repo path an opi-hub git source ends with
const HUB_REPO: &str = "/opi-hub";

/// Quoted value of one key in a line
fn quoted<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let start = line.find(&format!("{key} = \""))? + key.len() + 4;
    let end = line[start..].find('"')?;
    Some(&line[start..start + end])
}

/// Whether a git URL names the opi-hub repo
fn is_hub(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let path = path.trim_end_matches('/');
    path.strip_suffix(".git")
        .unwrap_or(path)
        .ends_with(HUB_REPO)
}

/// Commits an opi-hub source line names, None if it is not one
fn line_commits(line: &str) -> Option<Vec<Option<&str>>> {
    if let Some(url) = quoted(line, "git") {
        return is_hub(url).then(|| vec![quoted(line, "rev")]);
    }
    let url = quoted(line, "source")?.strip_prefix("git+")?;
    if !is_hub(url) {
        return None;
    }
    let (url, resolved) = url.split_once('#').unwrap_or((url, ""));
    let rev = url
        .split_once('?')
        .and_then(|(_, query)| query.split('&').find_map(|pair| pair.strip_prefix("rev=")));
    Some(vec![rev, (!resolved.is_empty()).then_some(resolved)])
}

/// opi-hub source lines of one file with their commits
fn sources<'a>(file: &'a str, text: &'a str) -> Vec<(String, Vec<Option<&'a str>>)> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            line_commits(line).map(|commits| (format!("{file}:{}: {line}", index + 1), commits))
        })
        .collect()
}

/// Lines whose opi-hub source names no commit or not the common one
fn split_pins(manifest: &str, lock: &str) -> Vec<String> {
    let mut lines = sources("Cargo.toml", manifest);
    lines.extend(sources("Cargo.lock", lock));
    let named: Vec<&str> = lines
        .iter()
        .flat_map(|(_, commits)| commits.iter().flatten().copied())
        .collect();
    let common = named
        .iter()
        .max_by_key(|commit| named.iter().filter(|other| other == commit).count())
        .copied();
    lines
        .into_iter()
        .filter(|(_, commits)| {
            commits
                .iter()
                .any(|commit| commit.is_none() || *commit != common)
        })
        .map(|(line, _)| line)
        .collect()
}

/// The one commit the real manifest pins
fn pinned() -> &'static str {
    MANIFEST
        .lines()
        .find_map(|line| line_commits(line)?.into_iter().next()?)
        .unwrap()
}

#[test]
fn every_hub_source_names_the_same_commit() {
    // Only one-line entries are read so both files must show one
    assert!(!sources("Cargo.toml", MANIFEST).is_empty());
    assert!(!sources("Cargo.lock", LOCK).is_empty());
    assert_eq!(split_pins(MANIFEST, LOCK), Vec::<String>::new());
}

#[test]
fn a_second_commit_is_named_by_its_line() {
    let manifest = MANIFEST.replacen(pinned(), "0000000000000000000000000000000000000000", 1);
    let split = split_pins(&manifest, LOCK);
    assert_eq!(split.len(), 1, "{split:?}");
    assert!(
        split[0].starts_with("Cargo.toml:") && split[0].contains("00000000"),
        "{split:?}"
    );
}

#[test]
fn a_source_without_a_commit_is_named() {
    let manifest = MANIFEST.replacen(&format!("rev = \"{}\"", pinned()), "branch = \"main\"", 1);
    let split = split_pins(&manifest, LOCK);
    assert_eq!(split.len(), 1, "{split:?}");
    assert!(
        split[0].starts_with("Cargo.toml:") && split[0].contains("branch = \"main\""),
        "{split:?}"
    );
}

#[test]
fn a_lock_source_on_another_commit_is_named() {
    let lock = LOCK.replacen(
        &format!("#{}", pinned()),
        "#0000000000000000000000000000000000000000",
        1,
    );
    let split = split_pins(MANIFEST, &lock);
    assert_eq!(split.len(), 1, "{split:?}");
    assert!(
        split[0].starts_with("Cargo.lock:") && split[0].contains("#00000000"),
        "{split:?}"
    );
}
