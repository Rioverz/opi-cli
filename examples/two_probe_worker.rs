//! Test probe worker listing two probes, else runs scripted worker

use std::process::{Command, ExitCode};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--discover") {
        let probe = |selector: &str, serial: &str| {
            serde_json::json!({
                "selector": selector,
                "serial": serial,
                "firmware": "scripted",
                "capabilities": ["cmsis-dap"],
                "connection_state": "available",
            })
        };
        println!(
            "{}",
            serde_json::json!([
                probe("scripted-probe", "SCRIPTED"),
                probe("scripted-probe-2", "OTHER"),
            ])
        );
        return ExitCode::SUCCESS;
    }
    // Map second probe with serial OTHER to other-probe scenario
    let second = args.iter().any(|arg| arg == "scripted-probe-2");
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| match arg.as_str() {
            "scripted-probe-2" => "scripted-probe".to_owned(),
            "success" if second => "other-probe".to_owned(),
            _ => arg,
        })
        .collect();
    let worker = std::env::var_os("OPI_SCRIPTED_WORKER").expect("OPI_SCRIPTED_WORKER");
    let status = Command::new(worker)
        .args(&args)
        .status()
        .expect("the scripted worker runs");
    ExitCode::from(u8::try_from(status.code().unwrap_or(1)).unwrap_or(1))
}
