//! opi-cli, a thin opi-hub client, some commands need no hub

pub mod commands;
pub mod confirm;
pub mod exit_codes;
pub mod lease;
pub mod life;
pub mod number;
pub mod out;
pub mod output;

mod control;
mod debug;
mod diagnostics;
mod doctor;
mod end;
mod feed;
mod flash;
mod gdb;
mod hub;
mod log;
mod mem;
mod points;
mod probe;
mod reg;
mod remember;
mod rtt;
mod semihosting;
mod session;
mod stack;
mod sym;
mod target;
mod update;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::PathBuf;

use opi_client::{Client, Options};
use opi_protocol::{Method, RttControlBlock};
use serde_json::json;

use crate::commands::{
    Cli, Command, CompletionShell, DiagnosticsVerb, FlashVerb, HubVerb, IdentityVerb, LogVerb,
    ProbeVerb, SessionVerb, SymVerb, TargetVerb,
};
use crate::confirm::Confirm;
use crate::end::EndSignal;
use crate::exit_codes::Exit;
use crate::lease::note;
use crate::life::{Connected, Forced, Start, StartFlags};
use crate::out::{Batch, Out};
use crate::output::{Failure, OwnName, Rendered, WARNING_PREFIX};
use crate::remember::Picking;
use crate::session::Ended;

/// Run a signal ends with its own interrupted document
#[derive(Debug, Clone, Copy)]
enum LongRun {
    Watch,
    Rtt,
    Semihosting,
    Flash(Method),
}

/// Fallback client name
pub const FALLBACK_CLIENT_ID: &str = "opi-cli";

/// Variable naming the session of a command given none
pub const SESSION_VARIABLE: &str = "OPI_SESSION";

/// Refusal of --raw with --json, no hub contact
const RAW_WITH_JSON: &str = "--raw writes bytes, so it cannot be used with --json";

/// Refusal of --raw with several channels, no hub contact
const RAW_WITH_SEVERAL: &str = "--raw reads one channel, so give one --channel";

/// Refusal of a blank hub flag
const BLANK_HUB: &str =
    "--hub is blank; give opi-hub's URL, or leave --hub out to use OPI_HUB_URL or the running hub";

/// Environment read at startup
#[derive(Debug, Default, Clone)]
pub struct Environment {
    /// opi-hub URL variable
    pub hub_url: Option<String>,
    /// Client name variable
    pub client_id: Option<String>,
    /// Session variable
    pub session: Option<String>,
    /// OS user name
    pub user: Option<String>,
    /// All variables, opi-hub directory rule and PATH
    pub vars: BTreeMap<String, OsString>,
    /// Running opi executable directory
    pub exe_dir: Option<PathBuf>,
    /// Stdin is a terminal so y/N can be answered
    pub interactive: bool,
}

/// Hub override, flag as given, else environment by `hub_url_from`
pub fn override_url(flag: Option<&str>, environment: &Environment) -> Option<String> {
    flag.map(str::to_owned)
        .or_else(|| opi_client::hub_url_from(environment.hub_url.as_deref()))
}

/// Client name from name flag, environment, OS user, then fallback
pub fn client_id(flag: Option<&str>, environment: &Environment) -> String {
    [
        flag,
        environment.client_id.as_deref(),
        environment.user.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|name| !name.is_empty())
    .unwrap_or(FALLBACK_CLIENT_ID)
    .to_owned()
}

/// Run one parsed command line
pub async fn run(mut cli: Cli, environment: &Environment, out: &Out) -> Exit {
    let outcome = match session_from_variable(&mut cli.command, environment) {
        Ok(false) => execute(&cli, environment, out).await,
        Ok(true) => execute(&cli, environment, out)
            .await
            .map_err(Failure::naming_session_variable),
        Err(failure) => Err(failure),
    };
    let told =
        matches!(&outcome, Err(failure) if failure.name() == OwnName::UnwritableFile.as_str());
    let (document, exit) = out::final_document(cli.global.json, outcome);
    out.send(document).await;
    if matches!(cli.command, Command::Rtt(_) | Command::Semihosting(_)) {
        return out.settle(exit, told).await;
    }
    exit
}

/// Fill a session the command line leaves open from the session variable
///
///   return: true when the variable named the session
fn session_from_variable(
    command: &mut Command,
    environment: &Environment,
) -> Result<bool, Failure> {
    let named = environment.session.as_deref().map(str::trim);
    let Some(named) = named.filter(|named| !named.is_empty()) else {
        return Ok(false);
    };
    let Some(session @ None) = command.session_mut() else {
        return Ok(false);
    };
    let id = named
        .parse()
        .map_err(|error| Failure::usage(&format!("{SESSION_VARIABLE} is `{named}`: {error}")))?;
    *session = Some(id);
    if matches!(command, Command::Gdb(_)) {
        note(&format!("using session {id} from {SESSION_VARIABLE}"));
    }
    Ok(true)
}

/// RTT args checked, control block from the ELF, before any hub contact
fn rtt_control_block(command: &Command) -> Result<Option<RttControlBlock>, Failure> {
    match command {
        Command::Rtt(args) => {
            rtt::check_down_channel(args)?;
            rtt::control_block(args)
        }
        _ => Ok(None),
    }
}

/// Refuse flags that cannot be used, no hub contact
fn refuse_flags(cli: &Cli) -> Result<(), Failure> {
    if cli
        .global
        .hub
        .as_deref()
        .is_some_and(|url| url.trim().is_empty())
    {
        return Err(Failure::usage(BLANK_HUB));
    }
    if let Command::Rtt(args) = &cli.command
        && args.raw
    {
        if cli.global.json {
            return Err(Failure::usage(RAW_WITH_JSON));
        }
        if rtt::channels(args).len() > 1 {
            return Err(Failure::usage(RAW_WITH_SEVERAL));
        }
    }
    Ok(())
}

async fn execute(cli: &Cli, environment: &Environment, out: &Out) -> Result<Rendered, Failure> {
    let flag = cli.global.hub.as_deref();
    refuse_flags(cli)?;
    let mut options = Options::default();
    options.name = client_id(cli.global.client_id.as_deref(), environment);
    let control_block = rtt_control_block(&cli.command)?;
    let (start, long_run) = match &cli.command {
        // Doctor renders a failed start itself; the old `opi hub doctor` runs the same code
        Command::Doctor
        | Command::Hub {
            verb: HubVerb::Doctor,
        } => return doctor::run(environment, flag, &options, out).await,
        Command::Hub {
            verb: HubVerb::Stop { yes, force: true },
        } => return stop_forced(*yes, environment, flag, &options, out).await,
        // Answered with no hub connect
        Command::Hub {
            verb: verb @ (HubVerb::Trust { .. } | HubVerb::Identity { .. }),
        } => return hub_key_verb(verb, environment, flag, &options).await,
        // No hub means no session to see or close
        Command::Hub {
            verb: HubVerb::Status | HubVerb::Stop { .. },
        }
        | Command::Session {
            verb:
                SessionVerb::List
                | SessionVerb::Status { .. }
                | SessionVerb::Detach { .. }
                | SessionVerb::Capabilities { .. },
        }
        // Core commands need a session
        | Command::Debug { .. }
        | Command::Reg { .. }
        | Command::Mem { .. }
        | Command::Bp { .. }
        | Command::Wp { .. }
        | Command::Stack(_)
        | Command::Control { .. } => (Start::Never, None),
        Command::Flash { verb } => (Start::Never, Some(LongRun::Flash(flash::method(verb)))),
        Command::Session {
            verb: SessionVerb::Watch { .. },
        } => (Start::Never, Some(LongRun::Watch)),
        Command::Rtt(_) => (Start::Never, Some(LongRun::Rtt)),
        Command::Semihosting(_) => (Start::Never, Some(LongRun::Semihosting)),
        Command::Hub {
            verb:
                HubVerb::Start {
                    log_values,
                    allow_unattended_takeover,
                },
        } => (
            Start::IfNone(start_flags(*log_values, *allow_unattended_takeover)),
            None,
        ),
        Command::Probe { .. }
        | Command::Session {
            verb: SessionVerb::Attach { .. },
        }
        | Command::Target { .. }
        | Command::Gdb(_) => (Start::IfNone(StartFlags::default()), None),
        // Read saved log without opi-hub
        Command::Log {
            verb: LogVerb::Show { file },
        } => {
            return log::show(
                file,
                cli.global.json,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
            );
        }
        // Read ELF symbols without opi-hub
        Command::Sym {
            verb: SymVerb::Find { elf, query },
        } => return sym::find(elf, query),
        // Gather report without opi-hub
        Command::Diagnostics {
            verb: DiagnosticsVerb::Create { output, yes },
        } => {
            let confirmed = confirm(*yes, environment);
            return diagnostics::create(output, confirmed, cli.global.json, environment, out).await;
        }
        // List commands without opi-hub
        Command::Commands => return Ok(list_commands()),
        // The install script stops a hub, opi itself contacts none
        Command::Update { check, yes } => return update::run(*check, *yes, environment, out).await,
        // Generate completions without opi-hub
        Command::Completions { shell } => return Ok(completions(*shell)),
    };
    let (connected, mut end) =
        match connect_or_cut(cli, environment, &options, start, long_run, out).await? {
            Ok(connected) => connected,
            Err(cut) => return Ok(cut),
        };
    let outcome = dispatch(
        cli,
        &connected,
        &options,
        control_block,
        environment,
        out,
        &mut end,
    )
    .await;
    connected.client.close().await;
    outcome
}

/// Connect raced against the end signal of a long run, then warn
///
/// Err holds the interrupted document of a run cut before it
async fn connect_or_cut(
    cli: &Cli,
    environment: &Environment,
    options: &Options,
    start: Start,
    long_run: Option<LongRun>,
    out: &Out,
) -> Result<Result<(Connected, EndSignal), Rendered>, Failure> {
    // Watch, rtt and flash end on a signal from the connect on
    let mut end = EndSignal::default();
    if let Some(long_run) = long_run {
        end = EndSignal::new();
        // A second signal never turns a sent flash into exit 0
        match long_run {
            LongRun::Flash(kind) => tokio::spawn(flash::exit_on_second(EndSignal::new(), kind)),
            LongRun::Semihosting => tokio::spawn(semihosting::exit_on_second(EndSignal::new())),
            LongRun::Watch | LongRun::Rtt => tokio::spawn(end::exit_on_second(EndSignal::new())),
        };
    }
    let flag = cli.global.hub.as_deref();
    let Some(connected) = end
        .before(life::connect(environment, flag, options, start))
        .await
    else {
        let cut = match long_run {
            Some(LongRun::Rtt) => Ok(rtt::cut(None, cli.global.json, out).await),
            // No firmware verdict and nothing flashed, so never exit 0
            Some(LongRun::Semihosting) => Err(semihosting::interrupted(out).await),
            Some(LongRun::Flash(_)) => Err(flash::interrupted()),
            // Unreachable for None, whose end listens to nothing
            Some(LongRun::Watch) | None => Ok(session::final_document(&Ended::Interrupted, 0)),
        };
        return cut.map(Err);
    };
    let connected = connected?;
    warn_bounds(&connected.client, out).await;
    Ok(Ok((connected, end)))
}

// Warn once when the hub call budgets are not in use
async fn warn_bounds(client: &Client, out: &Out) {
    if let Some(text) = client.bounds_source().warning() {
        let mut batch = Batch::default();
        batch.err(format!("{WARNING_PREFIX}{text}\n"));
        out.send(batch).await;
    }
}

async fn dispatch(
    cli: &Cli,
    connected: &Connected,
    options: &Options,
    control_block: Option<RttControlBlock>,
    environment: &Environment,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let client = &connected.client;
    let picking = Picking::new(environment, cli.global.json);
    match &cli.command {
        Command::Hub { verb } => hub_verb(verb, connected, environment).await,
        Command::Probe {
            verb: ProbeVerb::List,
        } => probe::list(client).await,
        Command::Probe {
            verb: ProbeVerb::Vtref { probe },
        } => probe::vtref(client, probe.as_deref(), &picking).await,
        Command::Session {
            verb: SessionVerb::Attach { attach },
        } => session::attach(client, attach, &picking, environment.session.as_deref()).await,
        Command::Session {
            verb: SessionVerb::List,
        } => session::list(client).await,
        Command::Session {
            verb: SessionVerb::Status { session },
        } => session::status(client, session.session).await,
        Command::Session {
            verb: SessionVerb::Detach { session },
        } => session::detach(client, session.session).await,
        Command::Session {
            verb: SessionVerb::Watch { session },
        } => session::watch(client, *session, cli.global.json, out, end, options).await,
        Command::Session {
            verb: SessionVerb::Capabilities { session },
        } => session::capabilities(client, session.session).await,
        Command::Target {
            verb: TargetVerb::List,
        } => target::list(client).await,
        Command::Target {
            verb: TargetVerb::Search { text },
        } => target::search(client, text).await,
        Command::Target {
            verb: TargetVerb::Resolve { probe, transport },
        } => target::resolve(client, probe.as_deref(), *transport, &picking).await,
        Command::Debug { verb } => debug::run(client, verb).await,
        Command::Reg { verb } => reg::run(client, verb).await,
        Command::Mem { verb } => mem::run(client, verb).await,
        Command::Bp { verb } => points::breakpoint(client, verb).await,
        Command::Wp { verb } => points::watchpoint(client, verb).await,
        Command::Stack(args) => stack::run(client, args).await,
        Command::Flash { verb } => {
            flash_verb(
                verb,
                connected,
                options,
                environment,
                cli.global.json,
                out,
                end,
            )
            .await
        }
        Command::Control { verb } => control::run(client, verb, environment.interactive).await,
        Command::Rtt(args) => {
            let json = cli.global.json;
            rtt::run(connected, options, args, control_block, json, out, end).await
        }
        Command::Semihosting(args) => {
            let read_cap = options.liveness.read_timeout;
            semihosting::run(client, args, read_cap, cli.global.json, out, end).await
        }
        Command::Gdb(args) => {
            let client_id = cli.global.client_id.as_deref();
            gdb::command(client, args, client_id, environment, &picking).await
        }
        // Answered before connect
        Command::Doctor
        | Command::Log { .. }
        | Command::Sym { .. }
        | Command::Diagnostics { .. }
        | Command::Commands
        | Command::Update { .. }
        | Command::Completions { .. } => unreachable!(),
    }
}

/// Run one `opi hub` verb on the connected hub
async fn hub_verb(
    verb: &HubVerb,
    connected: &Connected,
    environment: &Environment,
) -> Result<Rendered, Failure> {
    match verb {
        HubVerb::Start {
            log_values,
            allow_unattended_takeover,
        } => {
            let flags = start_flags(*log_values, *allow_unattended_takeover);
            hub::start(connected, flags).await
        }
        HubVerb::Status => hub::status(&connected.client).await,
        HubVerb::Stop { yes, .. } => hub::stop(connected, confirm(*yes, environment), false).await,
        // Answered before connect
        HubVerb::Doctor | HubVerb::Trust { .. } | HubVerb::Identity { .. } => unreachable!(),
    }
}

/// Run one `opi flash` verb
async fn flash_verb(
    verb: &FlashVerb,
    connected: &Connected,
    options: &Options,
    environment: &Environment,
    json: bool,
    out: &Out,
    end: &mut EndSignal,
) -> Result<Rendered, Failure> {
    let (image, job, yes, session) = match verb {
        FlashVerb::Program {
            image,
            write,
            yes,
            session,
        } => (image, flash::Job::Program(write), yes, session),
        FlashVerb::Verify {
            image,
            skip_sections,
            yes,
            session,
        } => (image, flash::Job::Verify { skip_sections }, yes, session),
        FlashVerb::Erase { area, yes, session } => {
            let asked = flash::Erase {
                area: *area,
                session: session.session,
                confirm: confirm(*yes, environment),
            };
            return flash::erase(connected, options, &asked, json, out, end).await;
        }
    };
    let asked = flash::Request {
        image,
        job,
        session: session.session,
        confirm: confirm(*yes, environment),
    };
    flash::image(connected, options, &asked, json, out, end).await
}

/// `opi hub stop --force`: stop answering hub, else end its process
async fn stop_forced(
    yes: bool,
    environment: &Environment,
    flag: Option<&str>,
    options: &Options,
    out: &Out,
) -> Result<Rendered, Failure> {
    let confirm = confirm(yes, environment);
    match life::force_stop(environment, flag, options, &confirm).await? {
        Forced::Ended(rendered) => Ok(rendered),
        Forced::Answering(connected) => {
            warn_bounds(&connected.client, out).await;
            let outcome = hub::stop(&connected, confirm, true).await;
            connected.client.close().await;
            outcome
        }
    }
}

/// Run one `opi hub` key verb, which needs no hub connect
async fn hub_key_verb(
    verb: &HubVerb,
    environment: &Environment,
    flag: Option<&str>,
    options: &Options,
) -> Result<Rendered, Failure> {
    match verb {
        HubVerb::Trust { source } => hub::trust(environment, flag, source.source(), options).await,
        HubVerb::Identity {
            verb: IdentityVerb::Rotate,
        } => hub::rotate(environment),
        // Answered after connect
        HubVerb::Start { .. } | HubVerb::Status | HubVerb::Stop { .. } | HubVerb::Doctor => {
            unreachable!()
        }
    }
}

/// opi-hub start flags from the `opi hub start` options
fn start_flags(log_values: bool, allow_unattended_takeover: bool) -> StartFlags {
    StartFlags {
        log_values,
        allow_unattended_takeover,
    }
}

/// Confirmation from --yes and the terminal
fn confirm(yes: bool, environment: &Environment) -> Confirm {
    Confirm {
        yes,
        interactive: environment.interactive,
    }
}

/// Command list of path and help, aligned, in tree order
fn list_commands() -> Rendered {
    let commands = commands::command_list();
    let width = commands
        .iter()
        .map(|(path, _)| path.len())
        .max()
        .unwrap_or(0);
    let mut human = String::new();
    for (path, about) in &commands {
        // String write cannot fail
        let _ = writeln!(human, "{path:<width$}  {about}");
    }
    let listed: Vec<_> = commands
        .iter()
        .map(|(command, about)| json!({"command": command, "about": about}))
        .collect();
    Rendered {
        json: json!({"commands": listed}),
        human,
    }
}

/// Shell completion script with fixed name opi, never exe file name
fn completions(shell: CompletionShell) -> Rendered {
    let generator = match shell {
        CompletionShell::Bash => clap_complete::Shell::Bash,
        CompletionShell::Zsh => clap_complete::Shell::Zsh,
        CompletionShell::Fish => clap_complete::Shell::Fish,
        CompletionShell::Powershell => clap_complete::Shell::PowerShell,
    };
    let mut script = Vec::new();
    clap_complete::generate(
        generator,
        &mut <Cli as clap::CommandFactory>::command(),
        "opi",
        &mut script,
    );
    let script = String::from_utf8_lossy(&script).into_owned();
    Rendered {
        json: json!({"shell": generator.to_string(), "script": script}),
        human: script,
    }
}

/// What one session file gave the fuzz entry
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Debug)]
pub struct SessionFileRead {
    /// Event and unreadable line counts of opi log show in JSON mode
    pub json_counts: (u64, u64),
    /// The same counts in text mode
    pub text_counts: (u64, u64),
    /// Failed operations the diagnostics reader keeps
    pub errors: usize,
    /// Failing session the diagnostics reader names
    pub failing: Option<opi_protocol::SessionId>,
}

/// Session file bytes through log show and diagnostics (fuzz harness)
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn session_file_for_fuzzing(bytes: &[u8]) -> SessionFileRead {
    let mut sink = std::io::sink();
    let json_counts = log::show_lines(&mut &bytes[..], true, &mut sink, &mut |_| {})
        .expect("a byte slice reader never fails");
    let text_counts = log::show_lines(&mut &bytes[..], false, &mut sink, &mut |_| {})
        .expect("a byte slice reader never fails");
    let (errors, failing) = diagnostics::read_for_fuzzing(bytes);
    SessionFileRead {
        json_counts,
        text_counts,
        errors,
        failing,
    }
}

/// Most arguments the argument fuzz entry reads after opi
#[cfg(any(test, feature = "test-support"))]
const FUZZ_MAX_ARGS: usize = 32;

/// What one argument list gave the fuzz entry
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Debug)]
pub struct ArgsRead {
    /// Arguments read after opi
    pub args: usize,
    /// Parse accepted the arguments
    pub parsed: bool,
    /// Help or version text asked for
    pub help_or_version: bool,
    /// Usage error line
    pub usage: Option<String>,
    /// Command path the arguments name
    pub command: String,
}

/// Argument bytes through the parse path of main (fuzz harness)
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn args_for_fuzzing(bytes: &[u8]) -> ArgsRead {
    use clap::Parser as _;
    let args: Vec<OsString> = bytes
        .split(|byte| *byte == b'\n')
        .take(FUZZ_MAX_ARGS)
        .map(|arg| {
            // Raw bytes as a shell passes them
            #[cfg(unix)]
            let arg = <OsString as std::os::unix::ffi::OsStringExt>::from_vec(arg.to_vec());
            // Lossy read for UTF-16 Windows arguments
            #[cfg(not(unix))]
            let arg = OsString::from(String::from_utf8_lossy(arg).into_owned());
            arg
        })
        .collect();
    let command = commands::named_command(&args);
    let mut read = ArgsRead {
        args: args.len(),
        parsed: false,
        help_or_version: false,
        usage: None,
        command,
    };
    match Cli::try_parse_from(std::iter::once(OsString::from("opi")).chain(args.iter().cloned())) {
        Ok(_) => read.parsed = true,
        // Main prints this text on stdout
        Err(error) if !error.use_stderr() => {
            let _ = error.render();
            read.help_or_version = true;
        }
        Err(error) => read.usage = Some(output::usage_error(&error, &read.command)),
    }
    read
}

/// What one list of RTT read replies gave the fuzz entry
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[derive(Debug)]
pub struct RttRepliesRead {
    /// Replies shown
    pub shown: usize,
    /// Reply lines that did not decode
    pub skipped: usize,
    /// End cursor unless still at a word
    pub next: Option<u64>,
    /// Lost bytes at the end once settings ran
    pub lost: Option<u64>,
}

/// RTT read reply bytes through the reply fold (fuzz harness)
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn rtt_replies_for_fuzzing(bytes: &[u8]) -> RttRepliesRead {
    rtt::replies_for_fuzzing(bytes)
}

#[cfg(test)]
mod tests;
