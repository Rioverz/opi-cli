//! Command tree with every noun, verb, flag and help line

use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use opi_client::TrustSource;
use opi_identity::Fingerprint;
use opi_protocol::{MAX_STACK_FRAMES, RttFrom, RttFromWord, SessionId};

use crate::number;

/// Command line, about text set in attribute
#[derive(Debug, Parser)]
#[command(
    name = "opi",
    version,
    about = "The command-line client of opi-hub",
    long_about = None,
    propagate_version = true,
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: Command,
}

/// Global flags
#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// Print one JSON document on stdout; everything else goes to stderr
    #[arg(long, global = true)]
    pub json: bool,
    #[arg(
        long,
        global = true,
        hide = true,
        value_name = "URL",
        help = "opi-hub's URL, overrides OPI_HUB_URL, for example wss://127.0.0.1:8391; with \
                OPI_HUB_KEY_FILE, the key file of that hub; never starts a hub; a blank value is refused"
    )]
    pub hub: Option<String>,
    #[arg(
        long,
        global = true,
        value_name = "NAME",
        help = "The name this client shows opi-hub; overrides OPI_CLIENT_ID; default: your user name"
    )]
    pub client_id: Option<String>,
}

/// Nouns, one per opi-hub method family
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check the whole setup: opi-hub, its probes and what to fix; starts the hub if none answers
    Doctor,
    /// opi-hub itself
    Hub {
        #[command(subcommand)]
        verb: HubVerb,
    },
    /// Debug probes
    Probe {
        #[command(subcommand)]
        verb: ProbeVerb,
    },
    /// Debug sessions: one probe attached to one target
    Session {
        #[command(subcommand)]
        verb: SessionVerb,
    },
    /// The targets opi-hub knows, and the one on a probe
    Target {
        #[command(subcommand)]
        verb: TargetVerb,
    },
    /// Run control of a session's core; needs control, taken if no one holds it
    Debug {
        #[command(subcommand)]
        verb: DebugVerb,
    },
    /// The core's registers; a write needs control, taken if no one holds it
    Reg {
        #[command(subcommand)]
        verb: RegVerb,
    },
    /// Target memory; a write needs control, taken if no one holds it
    Mem {
        #[command(subcommand)]
        verb: MemVerb,
    },
    /// Print the halted core's call stack; needs no control, --elf takes it if no one holds it
    Stack(StackArgs),
    /// Hardware breakpoints; needs control, taken if no one holds it
    Bp {
        #[command(subcommand)]
        verb: BpVerb,
    },
    /// Watchpoints; needs control, taken if no one holds it
    Wp {
        #[command(subcommand)]
        verb: WpVerb,
    },
    /// The target's flash; needs control, taken if no one holds it
    Flash {
        #[command(subcommand)]
        verb: FlashVerb,
    },
    /// Who controls a session
    Control {
        #[command(subcommand)]
        verb: ControlVerb,
    },
    /// Print a session's RTT text as it arrives, until Ctrl-C, --until or --timeout; --input also sends stdin to the target
    Rtt(RttArgs),
    #[command(
        about = "Print the firmware's semihosting console text as it arrives, until it exits; an error \
                 exit gives exit 12"
    )]
    Semihosting(SemihostingArgs),
    /// Print the line that connects GDB to a probe's session; opens one if none
    Gdb(GdbArgs),
    /// The session files opi-hub saves; never contacts a hub
    Log {
        #[command(subcommand)]
        verb: LogVerb,
    },
    /// Symbols in an ELF file; never contacts an opi-hub
    Sym {
        #[command(subcommand)]
        verb: SymVerb,
    },
    /// A report file to attach to a bug report; never contacts an opi-hub
    Diagnostics {
        #[command(subcommand)]
        verb: DiagnosticsVerb,
    },
    /// Look for a newer OPI release on GitHub and install it after a yes
    Update {
        /// Only report whether a newer release exists, install nothing
        #[arg(long, conflicts_with = "yes")]
        check: bool,
        /// Install a newer release without asking
        #[arg(long)]
        yes: bool,
    },
    /// List every command with its one-line help; never contacts an opi-hub
    Commands,
    /// Print the completion script for a shell; never contacts an opi-hub
    #[command(long_about = COMPLETIONS_HELP)]
    Completions {
        /// The shell the script is for
        shell: CompletionShell,
    },
}

impl Command {
    /// Session named on the command line, open for the session variable
    ///
    ///   return: None when the command never reads the variable
    pub(crate) fn session_mut(&mut self) -> Option<&mut Option<SessionId>> {
        let arg = match self {
            Self::Session { verb } => match verb {
                SessionVerb::Status { session }
                | SessionVerb::Detach { session }
                | SessionVerb::Capabilities { session } => session,
                // Watch with no session flag shows every session
                SessionVerb::Attach { .. } | SessionVerb::List | SessionVerb::Watch { .. } => {
                    return None;
                }
            },
            Self::Debug { verb } => match verb {
                DebugVerb::Halt { session, .. }
                | DebugVerb::Run { session }
                | DebugVerb::Step { session }
                | DebugVerb::Reset { session }
                | DebugVerb::ResetHalt { session, .. }
                | DebugVerb::StopReason { session }
                | DebugVerb::WaitHalted { session, .. } => session,
            },
            Self::Reg { verb } => match verb {
                RegVerb::List { session }
                | RegVerb::Read { session, .. }
                | RegVerb::Write { session, .. } => session,
            },
            Self::Mem { verb } => match verb {
                MemVerb::Read { session, .. } | MemVerb::Write { session, .. } => session,
            },
            Self::Bp { verb } => match verb {
                BpVerb::Set { at } | BpVerb::Clear { at } => &mut at.session,
            },
            Self::Wp { verb } => match verb {
                WpVerb::Set { at, .. } | WpVerb::Clear { at } => &mut at.session,
            },
            Self::Flash { verb } => match verb {
                FlashVerb::Program { session, .. }
                | FlashVerb::Verify { session, .. }
                | FlashVerb::Erase { session, .. } => session,
            },
            Self::Control { verb } => match verb {
                ControlVerb::Force { session, .. } => session,
            },
            Self::Stack(args) => &mut args.session,
            Self::Rtt(args) => &mut args.session,
            Self::Semihosting(args) => &mut args.session,
            // A named probe picks the session
            Self::Gdb(args) => return args.probe.is_none().then_some(&mut args.session),
            Self::Doctor
            | Self::Hub { .. }
            | Self::Probe { .. }
            | Self::Target { .. }
            | Self::Log { .. }
            | Self::Sym { .. }
            | Self::Diagnostics { .. }
            | Self::Update { .. }
            | Self::Commands
            | Self::Completions { .. } => return None,
        };
        Some(&mut arg.session)
    }
}

/// Completions help: how each shell loads the script
const COMPLETIONS_HELP: &str = "\
Print the completion script for a shell; never contacts an opi-hub

Load it from the shell's startup file:
  bash        eval \"$(opi completions bash)\" in ~/.bashrc
  zsh         source <(opi completions zsh) in ~/.zshrc, after compinit
  fish        opi completions fish | source in ~/.config/fish/config.fish
  powershell  opi completions powershell | Out-String | Invoke-Expression in $PROFILE";

/// `opi hub ...`
#[derive(Debug, Subcommand)]
pub enum HubVerb {
    /// Start opi-hub if none answers, and show it
    Start {
        /// Start an opi-hub that saves memory and register values in its session files; only when this command starts it
        #[arg(long)]
        log_values: bool,
        /// Start an opi-hub that lets a client take a session with no person asking (--yes); only when this command starts it
        #[arg(long)]
        allow_unattended_takeover: bool,
    },
    /// Show the running opi-hub; never starts one
    Status,
    /// Stop opi-hub; asks first when sessions are open
    Stop {
        /// Do not ask; stop even when sessions are open
        #[arg(long)]
        yes: bool,
        /// Also cut a started flash, or end an opi-hub that does not answer or speaks another Hub API
        #[arg(long)]
        force: bool,
    },
    /// The old name of `opi doctor`, kept for scripts and older docs
    #[command(hide = true)]
    Doctor,
    #[command(
        about = "Save the opi-hub key a named key file's hub must show; needs OPI_HUB_KEY_FILE and the hub's URL"
    )]
    Trust {
        #[command(flatten)]
        source: TrustArgs,
    },
    /// opi-hub's own key
    Identity {
        #[command(subcommand)]
        verb: IdentityVerb,
    },
}

/// Where `opi hub trust` takes the opi-hub key from, one of two
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct TrustArgs {
    /// The key fingerprint `opi doctor` prints where opi-hub runs
    #[arg(long, value_name = "FINGERPRINT", value_parser = parse_fingerprint)]
    pub fingerprint: Option<Fingerprint>,
    /// A file holding opi-hub's certificate (PEM)
    #[arg(long, value_name = "FILE")]
    pub cert: Option<PathBuf>,
}

impl TrustArgs {
    pub fn source(&self) -> TrustSource {
        match (&self.fingerprint, &self.cert) {
            (Some(fingerprint), _) => TrustSource::Fingerprint(*fingerprint),
            (None, Some(cert)) => TrustSource::Certificate(cert.clone()),
            // The clap group is required and takes exactly one
            (None, None) => unreachable!(),
        }
    }
}

fn parse_fingerprint(text: &str) -> Result<Fingerprint, String> {
    Fingerprint::from_str(text).map_err(|error| error.to_string())
}

/// `opi hub identity ...`
#[derive(Debug, Subcommand)]
pub enum IdentityVerb {
    #[command(about = "Make a new opi-hub key; the hub must be stopped")]
    Rotate,
}

/// `opi probe ...`
#[derive(Debug, Subcommand)]
pub enum ProbeVerb {
    /// List the probes opi-hub sees
    List,
    /// Show the target voltage a probe measures; starts opi-hub if none answers
    Vtref {
        /// The probe: its selector or serial, else its kind or a serial prefix that only one probe matches
        #[arg(long, value_name = "SELECTOR|SERIAL|KIND|SERIAL-PREFIX")]
        probe: Option<String>,
    },
}

/// `opi session ...`
#[derive(Debug, Subcommand)]
pub enum SessionVerb {
    /// Open a session that stays open with no controller after opi-cli exits
    Attach {
        #[command(flatten)]
        attach: AttachArgs,
    },
    /// List the open sessions
    List,
    /// Show one session
    Status {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Close a session; needs control, taken if no one holds it
    Detach {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Print the sessions' events as they happen, until Ctrl-C
    Watch {
        #[arg(
            long,
            value_name = "ID",
            help = "Only this session's events; it ends when that session closes; OPI_SESSION is not read"
        )]
        session: Option<SessionId>,
    },
    /// Show what a session can do: debug, flash, breakpoints, watchpoints, transport
    Capabilities {
        #[command(flatten)]
        session: SessionArg,
    },
}

/// Attach flags
#[derive(Debug, Args)]
pub struct AttachArgs {
    /// The probe: its selector or serial, else its kind or a serial prefix that only one probe matches
    #[arg(long, value_name = "SELECTOR|SERIAL|KIND|SERIAL-PREFIX")]
    pub probe: Option<String>,
    /// The target's name; default: the one opi-hub identifies
    #[arg(long, value_name = "NAME")]
    pub target: Option<String>,
    /// Wire protocol, else opi-hub picks
    #[arg(long, value_enum)]
    pub transport: Option<TransportArg>,
    /// Attach while the target is held in reset
    #[arg(long)]
    pub under_reset: bool,
    /// Probe clock in kHz (default: the probe's own clock)
    #[arg(long, value_name = "KHZ")]
    pub speed: Option<u32>,
    #[arg(
        long,
        help = "Serve the firmware's semihosting console output; for debug builds only: without a \
                debugger such a firmware stops at its first call"
    )]
    pub semihosting: bool,
}

/// Session flag
#[derive(Debug, Args)]
pub struct SessionArg {
    #[arg(
        long,
        value_name = "ID",
        help = "The session; overrides OPI_SESSION; default: the only usable one, see \
                docs/hub-and-sessions.md"
    )]
    pub session: Option<SessionId>,
}

/// `opi target ...`
#[derive(Debug, Subcommand)]
pub enum TargetVerb {
    /// List opi-hub's target catalog
    List,
    /// Search opi-hub's target catalog
    Search {
        /// Text to match against each target's name, its aliases and its family
        text: String,
    },
    /// Identify the target on a probe
    Resolve {
        /// The probe: its selector or serial, else its kind or a serial prefix that only one probe matches
        #[arg(long, value_name = "SELECTOR|SERIAL|KIND|SERIAL-PREFIX")]
        probe: Option<String>,
        /// Wire protocol, else opi-hub picks
        #[arg(long, value_enum)]
        transport: Option<TransportArg>,
    },
}

/// `opi debug ...`
#[derive(Debug, Subcommand)]
pub enum DebugVerb {
    /// Halt the core
    ///
    /// Peripheral timers and watchdogs keep running while the core is halted, unless the
    /// chip's debug freeze bits are set, for example with opi mem write
    Halt {
        #[command(flatten)]
        session: SessionArg,
        #[command(flatten)]
        timeout: TimeoutArg,
    },
    /// Let the core run
    Run {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Step the halted core by one instruction
    Step {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Reset the core and let it run
    ///
    /// It does not wait for the firmware to start up. To stop at a known point, use
    /// reset-halt, set a breakpoint, then run
    Reset {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Reset the core and halt it at the reset vector
    ResetHalt {
        #[command(flatten)]
        session: SessionArg,
        #[command(flatten)]
        timeout: TimeoutArg,
    },
    /// Show the run state and why the core last stopped; needs no control
    StopReason {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Wait until the core halts, for at most --timeout-ms; needs no control
    WaitHalted {
        #[command(flatten)]
        session: SessionArg,
        #[command(flatten)]
        timeout: WaitTimeoutArg,
    },
}

/// Halt wait flag
#[derive(Debug, Args)]
pub struct TimeoutArg {
    /// How long opi-hub waits for the halt; default: the hub's
    #[arg(long, value_name = "MS")]
    pub timeout_ms: Option<u32>,
}

/// Longest halt wait in ms, ten minutes
pub const MAX_WAIT_HALTED_MS: u32 = 600_000;

/// Halt wait bound of `debug wait-halted`
#[derive(Debug, Args)]
pub struct WaitTimeoutArg {
    /// How long to wait for the halt, 1 to 600000
    #[arg(
        long,
        value_name = "MS",
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_WAIT_HALTED_MS))
    )]
    pub timeout_ms: u32,
}

/// `opi reg ...`
#[derive(Debug, Subcommand)]
pub enum RegVerb {
    /// List the core's registers and their values; needs no control
    List {
        #[command(flatten)]
        session: SessionArg,
    },
    /// Read one register; needs no control
    Read {
        /// The register's name, as `reg list` shows it
        name: String,
        #[command(flatten)]
        session: SessionArg,
    },
    /// Write one register
    Write {
        /// The register's name, as `reg list` shows it
        name: String,
        /// The value, decimal or 0x hex
        #[arg(value_parser = number::u64_value)]
        value: u64,
        #[command(flatten)]
        session: SessionArg,
    },
}

/// `opi mem ...`
#[derive(Debug, Subcommand)]
pub enum MemVerb {
    /// Read a block of memory; needs no control
    ///
    /// With --json, data holds the bytes as base64 and hex as hex digits, two per byte,
    /// the form opi mem write takes
    Read {
        /// The first address, decimal or 0x hex
        #[arg(value_parser = number::u64_value)]
        address: u64,
        /// How many bytes, 1 to 16384
        #[arg(value_parser = number::length)]
        length: usize,
        /// Every access is this many bits wide; the address and length must be multiples of it
        #[arg(long, value_enum)]
        width: Option<Width>,
        #[command(flatten)]
        session: SessionArg,
    },
    /// Write bytes to memory
    Write {
        /// The first address, decimal or 0x hex
        #[arg(value_parser = number::u64_value)]
        address: u64,
        /// The bytes as hex digits, two per byte, at most 16384 bytes, for example deadbeef
        #[arg(value_parser = number::bytes)]
        bytes: number::Bytes,
        /// Every access is this many bits wide; the address and length must be multiples of it
        #[arg(long, value_enum)]
        width: Option<Width>,
        /// Read the bytes back after the write and exit 8 at the first byte
        /// that differs. Reading can change a peripheral register, for
        /// example clear a flag or pop a FIFO. A match proves only that the
        /// bytes read back as written, so a write of bytes the address
        /// already held looks the same as a dropped one. A running core, DMA
        /// or a forced control take-over can change the span between the
        /// write and the read. It checks once, right after the write. A
        /// mismatch at a flash address means the chip dropped the write, use
        /// opi flash for flash
        #[arg(long)]
        verify: bool,
        #[command(flatten)]
        session: SessionArg,
    },
}

/// Access width in bits
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Width {
    /// 8-bit accesses
    #[value(name = "8")]
    Bits8,
    /// 16-bit accesses
    #[value(name = "16")]
    Bits16,
    /// 32-bit accesses
    #[value(name = "32")]
    Bits32,
}

/// Wire protocol between probe and target
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum TransportArg {
    /// Serial Wire Debug
    Swd,
    /// JTAG
    Jtag,
    /// Compact JTAG, long activation
    Cjtag,
    /// Compact JTAG, short activation
    #[value(name = "cjtag_short")]
    CjtagShort,
}

/// Session and address for breakpoints and watchpoints
#[derive(Debug, Args)]
pub struct AddressArg {
    /// The address, decimal or 0x hex
    #[arg(value_parser = number::u64_value)]
    pub address: u64,
    #[command(flatten)]
    pub session: SessionArg,
}

/// `opi bp ...`
#[derive(Debug, Subcommand)]
pub enum BpVerb {
    /// Set a hardware breakpoint
    Set {
        #[command(flatten)]
        at: AddressArg,
    },
    /// Clear a breakpoint
    Clear {
        #[command(flatten)]
        at: AddressArg,
    },
}

/// `opi wp ...`
#[derive(Debug, Subcommand)]
pub enum WpVerb {
    /// Set a watchpoint
    Set {
        #[command(flatten)]
        at: AddressArg,
        /// Which accesses stop the core
        #[arg(long, value_enum)]
        access: Access,
        #[arg(
            long,
            help = "Bytes to watch: 1, 2, 4 or a larger power of two the chip allows; the address \
                    must be a multiple of it [default: 4]"
        )]
        len: Option<u32>,
    },
    /// Clear a watchpoint
    Clear {
        #[command(flatten)]
        at: AddressArg,
    },
}

/// Watchpoint access
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Access {
    /// Reads of the address
    Read,
    /// Writes to the address
    Write,
    /// Reads and writes
    Access,
}

/// `opi flash ...`
#[derive(Debug, Subcommand)]
pub enum FlashVerb {
    /// Write an image to the target's flash; prints its events, then the result
    Program {
        #[command(flatten)]
        image: ImageArgs,
        #[command(flatten)]
        write: WriteArgs,
        /// Do not ask: yes to a failed target check, and to --chip-erase
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        session: SessionArg,
    },
    /// Compare the target's flash with an image, write nothing
    ///
    /// Exits 8 if they differ. Bytes outside the image are not compared,
    /// except on chips that flash with their own sequence (such as
    /// GD32H7): there other data in the same flash page also gives
    /// `verify_failed`. On some chips the compare resets the core, leaves it
    /// halted or overwrites target RAM. A warning then says so. A verify
    /// that only reads flash leaves the core as it was
    Verify {
        #[command(flatten)]
        image: ImageArgs,
        /// Do not compare this ELF section, unless it shares a load segment with
        /// one that is compared; repeat it for more
        #[arg(long = "skip-section", value_name = "NAME")]
        skip_sections: Vec<String>,
        /// Accept a failed target check without asking
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        session: SessionArg,
    },
    /// Erase the target's main flash, a range of it or all flash; asks first
    Erase {
        #[command(flatten)]
        area: EraseArgs,
        /// Do not ask: yes to the erase and to a failed target check
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        session: SessionArg,
    },
}

/// Image file of `opi flash program` and `opi flash verify`
#[derive(Debug, Clone, Args)]
pub struct ImageArgs {
    /// The image file: .elf, .hex, or .bin as raw
    pub file: PathBuf,
    /// The image's format; default: from the file's extension
    #[arg(long, value_enum)]
    pub format: Option<ImageFormatArg>,
    /// Where a raw image starts, decimal or 0x hex; needed for raw
    #[arg(long, value_name = "ADDRESS", value_parser = number::u64_value)]
    pub base_address: Option<u64>,
}

/// How `opi flash program` writes the image
#[derive(Debug, Clone, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "command line flags, all independent"
)]
pub struct WriteArgs {
    /// Do not read the image back after writing it
    #[arg(long)]
    pub no_verify: bool,
    /// Keep the bytes the image does not write. A program erases every
    /// sector the image touches, whole; this reads the rest of those
    /// sectors first and writes it back. Halt the core first if the
    /// firmware writes flash. A target whose flash erases only the
    /// whole chip refuses it before anything is erased
    #[arg(long)]
    pub restore_unwritten: bool,
    /// Compare each sector with the image first, and skip the sectors that
    /// already match
    #[arg(long)]
    pub preverify: bool,
    /// Erase the whole chip first, flash outside the image too; asks first
    #[arg(long, conflicts_with_all = ["restore_unwritten", "preverify"])]
    pub chip_erase: bool,
    /// Do not write this ELF section, unless it shares a load segment with
    /// one that is written; repeat it for more
    #[arg(long = "skip-section", value_name = "NAME")]
    pub skip_sections: Vec<String>,
    /// Try this when programming fails with timeouts
    #[arg(long)]
    pub disable_double_buffering: bool,
    /// Leave the core halted at the reset vector; default: the image runs
    #[arg(long)]
    pub halt: bool,
}

/// What `opi flash erase` erases (main flash with no flag)
#[derive(Debug, Clone, Copy, Args)]
pub struct EraseArgs {
    /// Erase every flash region, data flash and second banks too
    #[arg(long, conflicts_with_all = ["start", "end"])]
    pub all: bool,
    /// Erase only the sectors from this address, decimal or 0x hex
    #[arg(long, value_name = "ADDRESS", value_parser = number::u64_value, requires = "end")]
    pub start: Option<u64>,
    /// Where the range ends: the first address after it
    #[arg(long, value_name = "ADDRESS", value_parser = number::u64_value, requires = "start")]
    pub end: Option<u64>,
}

/// Image format
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImageFormatArg {
    /// An ELF file
    Elf,
    /// An Intel HEX file
    Hex,
    /// Raw bytes, starting at --base-address
    Raw,
}

/// Completion shell
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CompletionShell {
    /// Bash
    Bash,
    /// Zsh
    Zsh,
    /// Fish
    Fish,
    /// PowerShell
    Powershell,
}

/// Command paths in tree order, as the commands doc lists them
pub fn command_paths() -> Vec<String> {
    command_list().into_iter().map(|(path, _)| path).collect()
}

/// Command paths in tree order with one-line help
pub fn command_list() -> Vec<(String, String)> {
    fn walk(prefix: &str, command: &clap::Command, out: &mut Vec<(String, String)>) {
        let mut subcommands = command.get_subcommands().peekable();
        if subcommands.peek().is_none() {
            let about = command
                .get_about()
                .map(ToString::to_string)
                .unwrap_or_default();
            out.push((prefix.to_owned(), about));
        }
        // A hidden command is an alias, listed under its new name
        for sub in subcommands.filter(|sub| !sub.is_hide_set()) {
            walk(&format!("{prefix} {}", sub.get_name()), sub, out);
        }
    }
    let mut out = Vec::new();
    walk("opi", &<Cli as clap::CommandFactory>::command(), &mut out);
    out
}

/// Command path the arguments name, flags and values skipped
///
///   args: arguments after program name
pub fn named_command(args: &[OsString]) -> String {
    let root = <Cli as clap::CommandFactory>::command();
    let mut command = &root;
    let mut path = String::from("opi");
    let mut args = args.iter();
    while let Some(word) = args.next().and_then(|arg| arg.to_str()) {
        if word.starts_with('-') {
            // Global flags declared on root only
            if let Some(flag) = word.strip_prefix("--")
                && [command, &root]
                    .into_iter()
                    .flat_map(clap::Command::get_arguments)
                    .any(|arg| arg.get_long() == Some(flag) && arg.get_action().takes_values())
            {
                args.next();
            }
        } else if let Some(sub) = command.find_subcommand(word) {
            path.push(' ');
            path.push_str(sub.get_name());
            command = sub;
        } else {
            break;
        }
    }
    path
}

/// `opi log ...`
#[derive(Debug, Subcommand)]
pub enum LogVerb {
    /// Print a saved session file as `opi session watch` prints its events
    Show {
        /// The saved session file, from the sessions folder in opi-hub's log folder
        file: PathBuf,
    },
}

/// `opi sym ...`
#[derive(Debug, Subcommand)]
pub enum SymVerb {
    /// Print a symbol's address, size and kind, or the symbol that holds an address
    Find {
        /// The ELF file, with its symbol table
        elf: PathBuf,
        /// A symbol name, or an address in decimal or 0x hex
        query: String,
    },
}

/// `opi diagnostics ...`
#[derive(Debug, Subcommand)]
pub enum DiagnosticsVerb {
    /// Gather versions, OS, failing session and crash records into one file; shows it, then asks
    Create {
        /// The report file to write; must not exist
        #[arg(long, value_name = "FILE")]
        output: PathBuf,
        /// Do not ask; save the report as shown
        #[arg(long)]
        yes: bool,
    },
}

/// `opi control ...`
#[derive(Debug, Subcommand)]
pub enum ControlVerb {
    /// Take control of a session from its holder, then release it at once; asks first
    Force {
        /// Why, shown to every client of the session; required
        #[arg(long, value_name = "TEXT")]
        reason: String,
        #[command(flatten)]
        session: SessionArg,
        /// Do not ask; takes control as unattended, which opi-hub allows only when started with --allow-unattended-takeover
        #[arg(long)]
        yes: bool,
    },
}

/// Hidden global flags, each flag with value name and help line
pub fn advanced_options() -> Vec<(String, String)> {
    <Cli as clap::CommandFactory>::command()
        .get_arguments()
        .filter(|arg| arg.is_hide_set())
        .map(|arg| {
            let values = arg
                .get_value_names()
                .into_iter()
                .flatten()
                .map(|name| format!(" <{name}>"))
                .collect::<Vec<_>>()
                .concat();
            (
                format!("--{}{values}", arg.get_long().unwrap_or_default()),
                arg.get_help().map(ToString::to_string).unwrap_or_default(),
            )
        })
        .collect()
}

/// `opi rtt`
#[derive(Debug, Args)]
pub struct RttArgs {
    #[command(flatten)]
    pub session: SessionArg,
    /// The up channel to read; repeat it to read several, each line then starts with its channel
    #[arg(long, value_name = "N", default_values_t = [0])]
    pub channel: Vec<u32>,
    /// Where to start: latest for what comes next, oldest for what opi-hub kept, or a byte offset
    #[arg(long, value_name = "latest|oldest|OFFSET", default_value = "latest", value_parser = parse_from)]
    pub from: RttFrom,
    /// Write the channel's bytes to stdout as they are, for a binary
    /// stream such as defmt
    #[arg(long, conflicts_with_all = ["until", "list"])]
    pub raw: bool,
    /// Also send stdin to the target; takes control for the run
    #[arg(long)]
    pub input: bool,
    /// The down channel stdin goes to; default: --channel, required with several
    #[arg(long, value_name = "N", requires = "input")]
    pub down_channel: Option<u32>,
    /// The image's ELF, which gives the control block address; no RAM scan
    #[arg(long, value_name = "FILE", conflicts_with = "control_block")]
    pub elf: Option<PathBuf>,
    /// The control block's address, decimal or 0x hex; no RAM scan
    #[arg(long, value_name = "ADDRESS", value_parser = number::u64_value)]
    pub control_block: Option<u64>,
    /// Stop after the line that holds this text, 1 to 256 bytes; --from oldest also finds it in what opi-hub kept since
    /// the target's RTT was last attached
    #[arg(long, value_name = "TEXT", conflicts_with = "input", value_parser = parse_until)]
    pub until: Option<String>,
    /// Stop after this time; exit 7 if --until is given and its text was not seen
    #[arg(long, value_name = "SECONDS", conflicts_with = "input", value_parser = number::seconds)]
    pub timeout: Option<Duration>,
    /// List the target's RTT channels and exit
    #[arg(long, conflicts_with_all = ["input", "from", "until", "timeout"])]
    pub list: bool,
}

/// Most bytes of the text to stop at, as in opi-mcp
const MAX_UNTIL_BYTES: usize = 256;

/// Parse the text to stop at, 1 to max bytes
fn parse_until(text: &str) -> Result<String, String> {
    if (1..=MAX_UNTIL_BYTES).contains(&text.len()) {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "the text must be 1 to {MAX_UNTIL_BYTES} bytes, not {}",
            text.len()
        ))
    }
}

/// `opi semihosting`
#[derive(Debug, Args)]
pub struct SemihostingArgs {
    #[command(flatten)]
    pub session: SessionArg,
    #[arg(
        long,
        value_name = "latest|oldest|OFFSET",
        default_value = "oldest",
        value_parser = parse_from,
        help = "Where to start: oldest for all opi-hub kept, latest for what comes next, or a byte offset"
    )]
    pub from: RttFrom,
}

/// Parse RTT start word or byte offset
fn parse_from(text: &str) -> Result<RttFrom, String> {
    match text {
        "latest" => Ok(RttFrom::Word(RttFromWord::Latest)),
        "oldest" => Ok(RttFrom::Word(RttFromWord::Oldest)),
        offset => number::u64_value(offset)
            .map(RttFrom::Offset)
            .map_err(|_| format!("`{text}` is not latest, oldest or a byte offset")),
    }
}

/// `opi stack`
#[derive(Debug, Args)]
pub struct StackArgs {
    #[command(flatten)]
    pub session: SessionArg,
    /// The ELF file flashed on the target; loads its debug info first, which needs control
    #[arg(long, value_name = "FILE")]
    pub elf: Option<PathBuf>,
    /// Most frames to walk; default: opi-hub's 64
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_STACK_FRAMES))
    )]
    pub max_frames: Option<u32>,
}

/// `opi gdb ...`
#[derive(Debug, Args)]
pub struct GdbArgs {
    #[arg(
        long,
        value_name = "ID",
        conflicts_with = "probe",
        help = "The session, in place of --probe; overrides OPI_SESSION, as --probe does"
    )]
    pub session: Option<SessionId>,
    /// The probe: its selector or serial, else its kind or a serial prefix that only one probe matches
    #[arg(long, value_name = "SELECTOR|SERIAL|KIND|SERIAL-PREFIX")]
    pub probe: Option<String>,
    /// Take control from whoever holds the session, then release it for GDB; asks first
    #[arg(long, requires = "reason")]
    pub force: bool,
    /// Why, shown to every client of the session; only with --force
    #[arg(long, value_name = "TEXT", requires = "force")]
    pub reason: Option<String>,
    /// Do not ask; takes control as unattended, which opi-hub allows only when started with --allow-unattended-takeover
    #[arg(long, requires = "force")]
    pub yes: bool,
}
