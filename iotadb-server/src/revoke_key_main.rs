//! `iotadb-revoke-key <kleis-dir> <tenant> <key-id>`: revoke one API key by id through the
//! credential store's own `revoke` call (the same path the server's key routes and the tests use),
//! never by editing files. It prints what it revoked by name and id, and what remains.
//!
//! Refusals are explicit and non-zero: an unknown id, an id that belongs to another tenant, an id
//! that is already revoked, and a registry that cannot be opened or is locked (the library's own
//! error text is printed, so a running server's refusal is visible verbatim). Run it with
//! `iotadb-server` stopped: kleis holds an exclusive lock on the directory.

use std::process::ExitCode;

use iotadb_server::key_admin::{self, Revoke};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, tenant, id] = args.as_slice() else {
        eprintln!("usage: iotadb-revoke-key <kleis-dir> <tenant> <key-id>");
        return ExitCode::from(2);
    };
    let outcome = match key_admin::revoke(std::path::Path::new(dir), tenant, id) {
        Ok(outcome) => outcome,
        Err(e) => {
            eprintln!("iotadb-revoke-key: cannot open or write the credential store {dir}: {e}");
            return ExitCode::from(1);
        }
    };
    match outcome {
        Revoke::Revoked { name, remaining } => {
            println!("revoked key {name} ({id}) for tenant {tenant}");
            println!("remaining keys for tenant {tenant}: {}", remaining.len());
            print!("{}", key_admin::plain_lines(&remaining));
            ExitCode::SUCCESS
        }
        Revoke::Unknown => {
            eprintln!(
                "iotadb-revoke-key: unknown key id {id}: no key with that id exists in any tenant"
            );
            ExitCode::from(1)
        }
        Revoke::OtherTenant(owner) => {
            eprintln!("iotadb-revoke-key: key {id} belongs to tenant {owner}, not {tenant}; refusing to revoke it");
            ExitCode::from(1)
        }
        Revoke::AlreadyRevoked { name } => {
            eprintln!("iotadb-revoke-key: key {name} ({id}) in tenant {tenant} is already revoked; refusing to revoke it twice");
            ExitCode::from(1)
        }
    }
}
