//! Look up ELF symbols by name or address, no opi-hub contact

use std::fmt::Write as _;
use std::path::Path;

use opi_symbols::{Error, Symbol, Symbols};
use serde_json::{Value, json};

use crate::exit_codes::Exit;
use crate::number;
use crate::output::{Failure, OwnName, Rendered};

/// Symbols with the name, or the symbols that hold the address
pub fn find(elf: &Path, query: &str) -> Result<Rendered, Failure> {
    let symbols = Symbols::read(elf).map_err(|error| read_failure(elf, &error))?;
    match number::u64_value(query) {
        Ok(address) => holding(&symbols, address, elf),
        Err(_) => named(&symbols, query, elf),
    }
}

/// One line per symbol with the name
fn named(symbols: &Symbols, name: &str, elf: &Path) -> Result<Rendered, Failure> {
    let found = symbols.by_name(name);
    if found.is_empty() {
        return Err(no_symbol(format!(
            "no symbol named `{name}` in {}",
            elf.display()
        )));
    }
    let mut human = String::new();
    let mut listed = Vec::new();
    for symbol in found {
        // String write cannot fail
        let _ = writeln!(
            human,
            "{}  {}  {} bytes  {}",
            symbol.name,
            hex(symbol.address),
            symbol.size,
            symbol.kind.as_str()
        );
        listed.push(entry(symbol));
    }
    Ok(Rendered {
        json: json!({"symbols": listed}),
        human,
    })
}

/// One line per symbol that holds the address
fn holding(symbols: &Symbols, address: u64, elf: &Path) -> Result<Rendered, Failure> {
    let found = symbols.at(address);
    if found.is_empty() {
        return Err(no_symbol(format!(
            "no symbol holds {} in {}",
            hex(address),
            elf.display()
        )));
    }
    let mut human = String::new();
    let mut listed = Vec::new();
    for (symbol, offset) in found {
        // String write cannot fail
        let _ = writeln!(
            human,
            "{}  {}+0x{offset:x}  ({}, {} bytes, {})",
            hex(address),
            symbol.name,
            hex(symbol.address),
            symbol.size,
            symbol.kind.as_str()
        );
        let mut held = entry(symbol);
        held["offset"] = json!(offset);
        listed.push(held);
    }
    Ok(Rendered {
        json: json!({"symbols": listed}),
        human,
    })
}

/// Symbol as JSON with numbers kept as numbers
fn entry(symbol: &Symbol) -> Value {
    json!({
        "name": symbol.name,
        "address": symbol.address,
        "size": symbol.size,
        "kind": symbol.kind.as_str(),
    })
}

fn hex(address: u64) -> String {
    format!("0x{address:08x}")
}

/// File or ELF read failure named for scripts, exit 2
pub(crate) fn read_failure(elf: &Path, error: &Error) -> Failure {
    let (name, message) = match error {
        Error::Unreadable { .. } => (OwnName::UnreadableFile, error.to_string()),
        Error::NotElf(Some(source)) => (
            OwnName::NotElf,
            format!("{}: {error}: {source}", elf.display()),
        ),
        Error::NotElf(None) => (OwnName::NotElf, format!("{}: {error}", elf.display())),
        Error::NoSymbolTable => (
            OwnName::NoSymbolTable,
            format!("{}: {error}", elf.display()),
        ),
    };
    usage(name, message)
}

/// File that cannot be read as a read failure, exit 2
pub(crate) fn unreadable(path: &Path, source: std::io::Error) -> Failure {
    let error = Error::Unreadable {
        path: path.to_owned(),
        source,
    };
    read_failure(path, &error)
}

/// No symbol matches the query, exit 2
pub(crate) fn no_symbol(message: String) -> Failure {
    usage(OwnName::NoSymbol, message)
}

fn usage(name: OwnName, message: String) -> Failure {
    Failure::own(Exit::Usage, name, message)
}
