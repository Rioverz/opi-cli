//! Remembered probe, serial kept in per-user file across hub runs

use std::fmt;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use opi_protocol::ProbeIdentity;
use serde_json::{Value, json};

use crate::Environment;
use crate::life;
use crate::output::{Failure, WARNING_PREFIX};

/// Remembered probe file in opi-hub state folder
const FILE: &str = "opi-cli.json";

/// Probe flag word naming remembered probe
pub(crate) const REMEMBERED: &str = "remembered";

/// Probe pick inputs from environment and JSON flag
pub(crate) struct Picking {
    /// Remembered probe file, else why there is none
    pub(crate) file: Result<PathBuf, Failure>,
    /// Stdin terminal and no JSON flag
    pub(crate) terminal: bool,
}

/// Remembered probe file step that failed, printed as warning
#[derive(Debug)]
pub(crate) enum FileError<'a> {
    /// No per-user state folder
    NoFolder(&'a Failure),
    /// File unreadable or malformed
    Read(&'a Path, io::Error),
    /// File not written
    Write(&'a Path, io::Error),
}

impl fmt::Display for FileError<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoFolder(failure) => {
                write!(formatter, "no remembered probe file: {}", failure.message)
            }
            Self::Read(path, error) => write!(
                formatter,
                "cannot read the remembered probe from {}: {error}; going on without it",
                path.display()
            ),
            Self::Write(path, error) => write!(
                formatter,
                "cannot remember the probe in {}: {error}",
                path.display()
            ),
        }
    }
}

impl Picking {
    pub(crate) fn new(environment: &Environment, json: bool) -> Self {
        Self {
            file: life::state_dir(environment).map(|dir| dir.join(FILE)),
            terminal: environment.interactive && !json,
        }
    }

    /// Remembered serial, none when file or member missing
    pub(crate) fn remembered(&self) -> Result<Option<String>, FileError<'_>> {
        let path = self.file.as_ref().map_err(FileError::NoFolder)?;
        read_serial(path).map_err(|error| FileError::Read(path, error))
    }

    /// Remember chosen probe serial, none for a probe without one
    pub(crate) fn remember(&self, probe: &ProbeIdentity) -> Result<(), FileError<'_>> {
        let Some(serial) = &probe.serial else {
            return Ok(());
        };
        let path = self.file.as_ref().map_err(FileError::NoFolder)?;
        write_serial(path, serial).map_err(|error| FileError::Write(path, error))
    }
}

/// Warning line on stderr, exit unchanged
pub(crate) fn warn(error: &FileError<'_>) {
    // Ignore closed stderr
    writeln!(io::stderr(), "{WARNING_PREFIX}{error}").ok();
}

// Serial in file, none when file or member missing
fn read_serial(path: &Path) -> io::Result<Option<String>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let root: Value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !root.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a JSON object",
        ));
    }
    Ok(root["probe"]["serial"].as_str().map(str::to_owned))
}

// Replace serial through temp file and rename, other members kept
fn write_serial(path: &Path, serial: &str) -> io::Result<()> {
    let mut root = match std::fs::read(path) {
        // Malformed file replaced
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({})),
        Err(error) if error.kind() == io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(error),
    };
    if root["probe"]["serial"].as_str() == Some(serial) {
        return Ok(());
    }
    if !root["probe"].is_object() {
        root["probe"] = json!({});
    }
    root["probe"]["serial"] = json!(serial);
    let dir = path.parent().unwrap_or(Path::new("."));
    opi_crash::create_private_dir(dir)?;
    opi_crash::write_private_atomic(
        path,
        root.to_string().as_bytes(),
        opi_crash::Temporary::PerProcess,
        opi_crash::Durability::Plain,
    )
}
