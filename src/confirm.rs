//! Confirm step that cannot be undone, no terminal and no yes exits 2

use std::io::{BufRead, Write};

use crate::output::Failure;

/// Confirmation Sources
#[derive(Debug, Clone, Copy)]
pub struct Confirm {
    /// Yes flag given
    pub yes: bool,
    /// Stdin is a terminal
    pub interactive: bool,
}

/// Action before the step
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Go,
    Ask,
    Refuse,
}

impl Confirm {
    pub fn decision(self) -> Decision {
        match (self.yes, self.interactive) {
            (true, _) => Decision::Go,
            (false, true) => Decision::Ask,
            (false, false) => Decision::Refuse,
        }
    }

    /// Ask on stderr, read stdin off runtime so hub pings stay answered
    pub async fn ask(self, what: &str, question: &str) -> Result<(), Failure> {
        match self.decision() {
            Decision::Go => Ok(()),
            Decision::Refuse => Err(Failure::confirmation_needed(what)),
            Decision::Ask => {
                let prompt = format!("{what}\n{question}");
                let answer = tokio::task::spawn_blocking(move || {
                    ask_line(
                        &mut std::io::stdin().lock(),
                        &mut std::io::stderr(),
                        &prompt,
                    )
                })
                .await;
                match answer {
                    Ok(Ok(line)) if is_yes(&line) => Ok(()),
                    _ => Err(Failure::not_confirmed()),
                }
            }
        }
    }
}

/// Write prompt to output, read one answer line from input
pub(crate) fn ask_line(
    input: &mut impl BufRead,
    output: &mut impl Write,
    prompt: &str,
) -> std::io::Result<String> {
    // Answer decides even with stderr closed
    let _ = output.write_all(prompt.as_bytes());
    let _ = output.flush();
    let mut line = String::new();
    input.read_line(&mut line).map(|_| line)
}

/// Answer is y or yes in any letter case, empty line is no
pub fn is_yes(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}
