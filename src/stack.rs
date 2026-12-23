//! Call stack of a halted core, read without control

use std::fmt::Write as _;
use std::path::Path;

use opi_client::{Client, ClientError, Session};
use opi_protocol::{
    DebugLoadDebugInfoResult, DebugStackTraceResult, MAX_STACK_FRAMES, SessionId, StackFrameInfo,
    WorkerErrorCode,
};
use serde_json::json;

use crate::commands::StackArgs;
use crate::feed::address;
use crate::lease;
use crate::output::{Failure, Rendered};
use crate::sym::unreadable;

/// Added to a walk refused because the core runs
const NOT_HALTED_HINT: &str = "; halt it first: opi debug halt";

/// Added to a walk refused for want of debug info
const NO_DEBUG_INFO_HINT: &str = "; pass --elf with the ELF you flashed";

/// Last line when the walk stopped at its frame limit
const MORE_FRAMES: &str = "more frames may follow; --max-frames raises the limit";

/// Run stack command, never sends halt, run, step or reset
pub async fn run(client: &Client, args: &StackArgs) -> Result<Rendered, Failure> {
    let id = crate::session::pick(client, args.session.session).await?;
    let loaded = match &args.elf {
        Some(elf) => Some((elf.as_path(), load(client, id, elf).await?)),
        None => None,
    };
    let result = client
        .session(id)
        .stack_trace(args.max_frames)
        .await
        .map_err(|error| walk_failure(&error))?;
    rendered(
        id,
        loaded.as_ref().map(|(path, done)| (*path, done)),
        &result,
    )
}

/// Load the ELF's debug info under control, given back before the walk
async fn load(
    client: &Client,
    id: SessionId,
    elf: &Path,
) -> Result<DebugLoadDebugInfoResult, Failure> {
    let bytes = std::fs::read(elf).map_err(|error| unreadable(elf, error))?;
    // In pieces, so an ELF of any size fits the hub request limit
    let upload = client
        .upload(bytes.as_slice())
        .await
        .map_err(|error| Failure::client(&error))?;
    // The load uses the upload up, a refused one is discarded next call
    let leased = lease::with_control(client, id, async |session: &Session<'_>| {
        session.load_debug_info_upload(upload).await
    })
    .await?;
    if let Some(failure) = &leased.release_failure {
        lease::note(failure);
    }
    Ok(leased.result)
}

/// Walk failure, with the next step for the two worker refusals
fn walk_failure(error: &ClientError) -> Failure {
    let mut failure = Failure::client(error);
    let reason = match error {
        ClientError::Hub {
            data: Some(data), ..
        } => data.code.as_deref(),
        _ => None,
    };
    let hint = match reason {
        Some(code) if code == WorkerErrorCode::CoreNotHalted.as_str() => NOT_HALTED_HINT,
        Some(code) if code == WorkerErrorCode::NoDebugInfo.as_str() => NO_DEBUG_INFO_HINT,
        _ => return failure,
    };
    failure.message.push_str(hint);
    failure
}

/// One frame: number, function, pc, inline mark, then its place
fn frame_line(index: usize, frame: &StackFrameInfo) -> String {
    let mut line = format!("#{index} {} @ {}", frame.function, address(frame.pc));
    if frame.inlined {
        line.push_str(" (inline)");
    }
    if let Some(location) = &frame.location {
        line.push(' ');
        line.push_str(&location.file);
        if let Some(number) = location.line {
            let _ = write!(line, ":{number}");
            if let Some(column) = location.column {
                let _ = write!(line, ":{column}");
            }
        }
    }
    line
}

/// Text and JSON of a walk and the load before it
fn rendered(
    id: SessionId,
    loaded: Option<(&Path, &DebugLoadDebugInfoResult)>,
    result: &DebugStackTraceResult,
) -> Result<Rendered, Failure> {
    let mut human = String::new();
    if let Some((path, done)) = loaded {
        let _ = writeln!(
            human,
            "debug info loaded from {} ({} bytes)",
            path.display(),
            done.elf_bytes
        );
    }
    for (index, frame) in result.frames.iter().enumerate() {
        let _ = writeln!(human, "{}", frame_line(index, frame));
    }
    if result.truncated {
        let _ = writeln!(human, "{MORE_FRAMES} (at most {MAX_STACK_FRAMES})");
    }
    let mut json = json!({
        "session_id": id.to_string(),
        "frames": Failure::encode(&result.frames)?,
        "truncated": result.truncated,
    });
    if let Some((_, done)) = loaded {
        json["loaded"] = Failure::encode(done)?;
    }
    Ok(Rendered { json, human })
}
