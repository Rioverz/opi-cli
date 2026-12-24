//! Target memory, write through lease and opi-hub checks alignment

use std::fmt::Write as _;

use opi_client::{Client, Session};
use opi_protocol::{AccessWidth, Ack, MemoryBlock};
use serde_json::Value;

use crate::commands::{MemVerb, Width};
use crate::lease;
use crate::output::{Failure, Rendered};
use crate::session::pick;

/// Bytes per hex dump row
const ROW: usize = 16;

/// Run mem command
pub async fn run(client: &Client, verb: &MemVerb) -> Result<Rendered, Failure> {
    match verb {
        MemVerb::Read {
            address,
            length,
            width,
            session,
        } => {
            let id = pick(client, session.session).await?;
            let block = client
                .session(id)
                .read_memory(*address, *length, access_width(*width))
                .await
                .map_err(|error| Failure::client(&error))?;
            if block.truncated {
                lease::note(&format!(
                    "the block is truncated: {} of {length} bytes from {address:#x}",
                    block.data.len()
                ));
            }
            // data stays base64, hex is the form opi mem write takes
            let mut json = Failure::encode(&block)?;
            json["hex"] = Value::from(hex_digits(&block.data));
            Ok(Rendered {
                json,
                human: dump(&block),
            })
        }
        MemVerb::Write {
            address,
            bytes,
            width,
            verify,
            session,
        } => {
            let id = pick(client, session.session).await?;
            let data = bytes.0.clone();
            let expected = data.clone();
            let count = data.len();
            let width = access_width(*width);
            let leased = lease::with_control(client, id, async move |session: &Session<'_>| {
                let ack = session.write_memory(*address, data, width).await?;
                // A failed read stays inside Ok, the write is known done
                let read_back = if *verify {
                    Some(session.read_memory(*address, count, width).await)
                } else {
                    None
                };
                Ok((ack, read_back))
            })
            .await?;
            let what = format!("mem write {count} bytes at {address:#x}");
            let (ack, read_back) = leased.result;
            let release_failure = leased.release_failure;
            let Some(read_back) = read_back else {
                let leased = lease::Leased {
                    result: ack,
                    release_failure,
                };
                return lease::acked(&what, &leased);
            };
            if let Some(failure) = &release_failure {
                lease::note(failure);
            }
            let block = read_back.map_err(|error| {
                lease::note(&format!(
                    "the write was acknowledged (operation {}), the read-back failed",
                    ack.operation_id
                ));
                Failure::client(&error)
            })?;
            match first_difference(&expected, &block.data) {
                Some((offset, read)) => Err(Failure::read_back(
                    ack.operation_id,
                    address.wrapping_add(offset as u64),
                    expected[offset],
                    read,
                )),
                None => verified(&what, &ack),
            }
        }
    }
}

/// First offset whose byte does not read back, and byte read there
///
/// A short read differs at its first missing byte (none read)
pub(crate) fn first_difference(wrote: &[u8], read: &[u8]) -> Option<(usize, Option<u8>)> {
    wrote
        .iter()
        .zip(read)
        .position(|(wrote, read)| wrote != read)
        .map(|at| (at, Some(read[at])))
        .or_else(|| (read.len() < wrote.len()).then_some((read.len(), None)))
}

/// Render verified write, the Ack plus verified true
fn verified(what: &str, ack: &Ack) -> Result<Rendered, Failure> {
    let mut json = Failure::encode(ack)?;
    if let Some(object) = json.as_object_mut() {
        object.insert("verified".to_owned(), true.into());
    }
    Ok(Rendered {
        json,
        human: format!(
            "{what}: done and read back (operation {})\n",
            ack.operation_id
        ),
    })
}

/// Contract access width, none when flag absent
fn access_width(width: Option<Width>) -> Option<AccessWidth> {
    width.map(|width| match width {
        Width::Bits8 => AccessWidth::Bits8,
        Width::Bits16 => AccessWidth::Bits16,
        Width::Bits32 => AccessWidth::Bits32,
    })
}

/// Bytes as lowercase hex digits, two per byte, no separator
fn hex_digits(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            // Write to String cannot fail
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Hex dump of address, 16 bytes hex and printable text
fn dump(block: &MemoryBlock) -> String {
    if block.data.is_empty() {
        return "no bytes\n".to_owned();
    }
    let mut out = String::new();
    for (offset, row) in (0_u64..).step_by(ROW).zip(block.data.chunks(ROW)) {
        let hex: Vec<String> = row.iter().map(|byte| format!("{byte:02x}")).collect();
        let text: String = row
            .iter()
            .map(|&byte| {
                if byte.is_ascii_graphic() || byte == b' ' {
                    char::from(byte)
                } else {
                    '.'
                }
            })
            .collect();
        // Write to String cannot fail
        let _ = writeln!(
            out,
            "{:#010x}  {:<width$}  |{text}|",
            block.address.wrapping_add(offset),
            hex.join(" "),
            width = ROW * 3 - 1
        );
    }
    out
}
