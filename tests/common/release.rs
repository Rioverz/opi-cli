//! Local release site with stand-in install scripts for opi update

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tempfile::TempDir;

use super::{command, output_within, system_path, temp_dir};

/// Release newer than every opi-cli under test
pub const NEWER: &str = "999.1.2";
/// Script that opi update runs on this platform
pub const SCRIPT: &str = if cfg!(windows) {
    "install.ps1"
} else {
    "install.sh"
};

/// Stand-in script that writes down what opi-cli gave it, one value a line
///
/// Its error output must reach the terminal
pub const INSTALLS: &str = if cfg!(windows) {
    "[Console]::Error.WriteLine('script at work')\n\
     Set-Content -Path $env:MARKER -Value $env:OPI_INSTALL_BASE_URL, $env:OPI_UPDATE_FROM\n"
} else {
    "echo 'script at work' >&2\n\
     printf '%s\\n' \"$OPI_INSTALL_BASE_URL\" \"$OPI_UPDATE_FROM\" > \"$MARKER\"\n"
};

/// Stand-in script that prints lines and ends with an exit code
pub fn ends(lines: &[&str], exit: i32) -> String {
    let print = |line: &&str| {
        if cfg!(windows) {
            format!("[Console]::Out.WriteLine('{line}')\n")
        } else {
            format!("echo '{line}'\n")
        }
    };
    let printed: Vec<String> = lines.iter().map(print).collect();
    format!("{}exit {exit}\n", printed.concat())
}

/// Path and body of each file on the site
type Files = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// Where the site redirects to for the files, as GitHub does to another host
const FILE_HOST: &str = "/file-host";

/// Release site on loopback, its requests kept
///
/// Answers as the release pages of OPI on GitHub: every file is a redirect,
/// and the newest release sets cookies with it
pub struct Site {
    pub url: String,
    files: Files,
    requests: Arc<Mutex<Vec<String>>>,
    /// Holds the home, the temporary folder and the marker of the script
    pub dir: TempDir,
}

impl Site {
    /// Site whose newest release has this version and script
    pub fn new(version: &str, script: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let site = Self {
            url,
            files: Files::default(),
            requests: Arc::default(),
            dir: temp_dir(),
        };
        std::fs::create_dir(site.temporary()).unwrap();
        let first = format!("#!/bin/sh\nOPI_VERSION={version}\n");
        let (shell, own) = if cfg!(windows) {
            (first, script.to_owned())
        } else {
            let whole = format!("{first}{script}");
            (whole.clone(), whole)
        };
        site.put("/latest/download/install.sh", shell.as_bytes());
        site.put(&format!("/download/v{version}/{SCRIPT}"), own.as_bytes());
        // The script is not the first file of the list
        let sums = format!(
            "{} *opi-hub.tar.xz\n{} *{SCRIPT}\n",
            hash(b"another file"),
            hash(own.as_bytes())
        );
        site.put_sums(version, &sums);
        let (files, requests) = (site.files.clone(), site.requests.clone());
        // Ends with the test process
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream, &files, &requests);
            }
        });
        site
    }

    pub fn put(&self, path: &str, body: &[u8]) {
        let mut files = self.files.lock().unwrap();
        files.retain(|(held, _)| held != path);
        files.push((path.to_owned(), body.to_owned()));
    }

    /// Replace the checksum list of a release
    pub fn put_sums(&self, version: &str, sums: &str) {
        self.put(&format!("/download/v{version}/sha256.sum"), sums.as_bytes());
    }

    pub fn remove(&self, path: &str) {
        self.files.lock().unwrap().retain(|(held, _)| held != path);
    }

    /// Whole request heads so far
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Request paths so far, without the redirected ones
    pub fn paths(&self) -> Vec<String> {
        let first = |head: &String| head.lines().next().unwrap_or_default().to_owned();
        self.requests()
            .iter()
            .map(|head| {
                let line = first(head);
                line.split(' ').nth(1).unwrap_or_default().to_owned()
            })
            .filter(|path| !path.starts_with(FILE_HOST))
            .collect()
    }

    /// Temporary folder of the opi-cli runs
    pub fn temporary(&self) -> PathBuf {
        self.dir.path().join("tmp")
    }

    pub fn marker(&self) -> PathBuf {
        self.dir.path().join("marker")
    }

    /// Variables of an opi-cli run on this site, home and temporary folder own
    pub fn vars(&self) -> Vec<(String, OsString)> {
        let temporary = self.temporary();
        [
            ("PATH", system_path()),
            ("HOME", self.dir.path().into()),
            ("TMPDIR", temporary.clone().into()),
            ("TMP", temporary.clone().into()),
            ("TEMP", temporary.into()),
            ("NO_PROXY", "127.0.0.1".into()),
            ("MARKER", self.marker().into()),
            ("OPI_UPDATE_URL", self.url.clone().into()),
        ]
        .map(|(name, value)| (name.to_owned(), value))
        .into()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        command(Path::new(env!("CARGO_BIN_EXE_opi")), args, &self.vars())
    }

    pub fn opi(&self, args: &[&str]) -> Output {
        run(self.command(args), args)
    }
}

/// Output of a prepared opi-cli command
pub fn run(mut command: Command, args: &[&str]) -> Output {
    let child = command.spawn().expect("opi runs");
    output_within(child, Path::new("opi"), args)
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Keep one request and answer it with a redirect to its file, else 404
fn answer(stream: TcpStream, files: &Files, requests: &Mutex<Vec<String>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while reader.read_line(&mut head)? > 2 {}
    let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
    requests.lock().unwrap().push(head);
    let (hosted, path) = match path.strip_prefix(FILE_HOST) {
        Some(path) => (true, path),
        None => (false, path.as_str()),
    };
    let body = files
        .lock()
        .unwrap()
        .iter()
        .find(|(held, _)| held == path)
        .map(|(_, body)| body.clone());
    let (status, body) = match body {
        Some(body) if hosted => ("200 OK".to_owned(), body),
        Some(_) => {
            let cookies = if path.starts_with("/latest/") {
                "\r\nSet-Cookie: _gh_sess=leak; path=/; HttpOnly\r\nSet-Cookie: logged_in=no; path=/"
            } else {
                ""
            };
            let to = format!("302 Found\r\nLocation: {FILE_HOST}{path}{cookies}");
            (to, Vec::new())
        }
        None => ("404 Not Found".to_owned(), Vec::new()),
    };
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)
}
