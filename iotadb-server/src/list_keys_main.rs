//! `iotadb-list-keys <kleis-dir> <tenant> [--json]`: list one tenant's API keys by NAME and id,
//! with the non-secret metadata the store keeps (scopes, and in JSON: owner, created, expiry,
//! account binding). It NEVER prints a key value or anything derived from one: the store keeps
//! only `sha256(key)`, and this command only reads the metadata records. Run it with
//! `iotadb-server` stopped: kleis holds an exclusive lock on the directory.
//!
//! Plain output is one stable tab-separated line per key: `<id>\t<name>\t<scope>` (scopes
//! comma-joined). Exit 0 = listed (possibly zero keys), 1 = the store could not be opened,
//! 2 = usage.

use std::process::ExitCode;

use iotadb_server::key_admin;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (dir, tenant, json) = match args.as_slice() {
        [dir, tenant] => (dir, tenant, false),
        [dir, tenant, flag] if flag == "--json" => (dir, tenant, true),
        _ => {
            eprintln!("usage: iotadb-list-keys <kleis-dir> <tenant> [--json]");
            return ExitCode::from(2);
        }
    };
    let keys = match key_admin::list(std::path::Path::new(dir), tenant) {
        Ok(keys) => keys,
        Err(e) => {
            eprintln!("iotadb-list-keys: cannot open the credential store {dir}: {e}");
            return ExitCode::from(1);
        }
    };
    if json {
        println!("{}", key_admin::json(tenant, &keys));
    } else {
        print!("{}", key_admin::plain_lines(&keys));
    }
    ExitCode::SUCCESS
}
