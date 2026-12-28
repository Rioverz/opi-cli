//! opi-cli entry point, sole environment reader, read once

use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::Path;
use std::process::ExitCode;

use clap::Parser;
use opi_cli::commands::{Cli, named_command};
use opi_cli::exit_codes::Exit;
use opi_cli::life;
use opi_cli::out::Writer;
use opi_cli::output::usage_error;
use opi_cli::{Environment, SESSION_VARIABLE};

// Given argument that panics at start (crash record test)
const PANIC_AT_START: &str = "--panic-at-start";

fn main() -> ExitCode {
    let environment = Environment {
        hub_url: std::env::var(opi_client::HUB_URL_VARIABLE).ok(),
        client_id: std::env::var("OPI_CLIENT_ID").ok(),
        session: std::env::var(SESSION_VARIABLE).ok(),
        user: std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .ok(),
        // Skip variable with non-text name
        vars: std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value)))
            .collect(),
        exe_dir: std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf)),
        interactive: std::io::stdin().is_terminal(),
    };
    let crash_dir = life::hub_paths(&environment)
        .ok()
        .map(|paths| opi_crash::diagnostics_dir(&paths.log_dir));
    opi_crash::install("opi", env!("CARGO_PKG_VERSION"), crash_dir);
    // Test only, in no help text
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == PANIC_AT_START)
    {
        panic!("opi panic at start");
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // Help and version on stdout, exit 0
        Err(error) if !error.use_stderr() => error.exit(),
        // Other usage error as one stderr line, exit 2
        Err(error) => {
            let args: Vec<OsString> = std::env::args_os().skip(1).collect();
            eprintln!("opi: error: {}", usage_error(&error, &named_command(&args)));
            return ExitCode::from(Exit::Usage.code());
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("opi: error: cannot start the async runtime: {error}");
            return ExitCode::from(Exit::Internal.code());
        }
    };
    let writer = match Writer::start(Box::new(std::io::stdout()), Box::new(std::io::stderr())) {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!("opi: error: cannot start the output writer: {error}");
            return ExitCode::from(Exit::Internal.code());
        }
    };
    // Pipe reader leaving seen without a write, else at write time
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        std::io::stdout()
            .as_fd()
            .try_clone_to_owned()
            .and_then(|fd| writer.watch_reader(fd))
            .ok();
    }
    let out = writer.handle();
    let exit = runtime.block_on(async move {
        let exit = Box::pin(opi_cli::run(cli, &environment, &out)).await;
        // Drop last handle first, else finish waits for ever
        drop(out);
        // Joined off the runtime so a second signal still exits
        tokio::task::spawn_blocking(move || writer.finish())
            .await
            .ok();
        exit
    });
    // Stdin read of a cut question would hold a waiting drop for ever
    runtime.shutdown_background();
    ExitCode::from(exit.code())
}
