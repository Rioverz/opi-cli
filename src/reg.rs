//! Core registers, write through lease

use opi_client::{Client, Session};
use opi_protocol::RegisterValue;

use crate::commands::RegVerb;
use crate::lease;
use crate::output::{Failure, Rendered, text_table};
use crate::session::pick;

/// Run reg command
pub async fn run(client: &Client, verb: &RegVerb) -> Result<Rendered, Failure> {
    match verb {
        RegVerb::List { session } => {
            let id = pick(client, session.session).await?;
            let result = client
                .session(id)
                .list_registers()
                .await
                .map_err(|error| Failure::client(&error))?;
            Ok(Rendered {
                json: Failure::encode(&result)?,
                human: table(&result.registers),
            })
        }
        RegVerb::Read { name, session } => {
            let id = pick(client, session.session).await?;
            let register = client
                .session(id)
                .read_register(name)
                .await
                .map_err(|error| Failure::client(&error))?;
            Ok(Rendered {
                json: Failure::encode(&register)?,
                human: format!("{} = {}\n", register.name, value(&register)),
            })
        }
        RegVerb::Write {
            name,
            value,
            session,
        } => {
            let id = pick(client, session.session).await?;
            let leased = lease::with_control(client, id, async |session: &Session<'_>| {
                session.write_register(name, *value).await
            })
            .await?;
            lease::acked(&format!("reg write {name} = {value:#x}"), &leased)
        }
    }
}

/// Value as hex or unavailable
fn value(register: &RegisterValue) -> String {
    if register.available {
        format!("{:#010x}", register.value)
    } else {
        "unavailable".to_owned()
    }
}

pub(crate) fn table(registers: &[RegisterValue]) -> String {
    if registers.is_empty() {
        return "no registers\n".to_owned();
    }
    let rows = registers
        .iter()
        .map(|register| [register.name.clone(), value(register)])
        .collect();
    text_table(["NAME", "VALUE"], rows)
}
