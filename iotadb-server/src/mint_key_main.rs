//! `iotadb-mint-key <kleis-dir> <tenant> <name> <out-file>`: mint one kleis API key with the scope `iotadb:access` and
//! write it to `<out-file>` (created new, mode 0600, never overwritten). The key is NEVER printed or logged; the
//! command prints only the key id and the path. Run it with `iotadb-server` stopped: kleis holds an exclusive lock on
//! the directory. The key is what a client reads from its `IOTADB_KEY_FILE`.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::process::ExitCode;

use kleis::{CreateKeyMeta, CredentialStore};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, tenant, name, out, options @ ..] = args.as_slice() else {
        eprintln!("usage: iotadb-mint-key <kleis-dir> <tenant> <name> <out-file> [--dataset-read|--dataset-write|--model-read|--model-write org/repo]");
        return ExitCode::from(2);
    };
    let scope = match options {
        [] => Some("iotadb:access".to_owned()),
        [flag, repo] if flag == "--dataset-read" || flag == "--dataset-write" =>
            iotadb_server::face_auth::dataset_scope(repo, flag == "--dataset-write"),
        [flag, repo] if flag == "--model-read" || flag == "--model-write" =>
            iotadb_server::face_auth::model_scope(repo, flag == "--model-write"),
        _ => None,
    };
    let Some(scope) = scope else {
        eprintln!("invalid repository scope");
        return ExitCode::from(2);
    };
    let mut store = match CredentialStore::open(dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("iotadb-mint-key: cannot open the credential store {dir}: {e}");
            return ExitCode::from(1);
        }
    };
    let meta = CreateKeyMeta {
        owner_sub: name.clone(),
        scopes: vec![scope.clone()],
        ..CreateKeyMeta::default()
    };
    // Create the output file BEFORE minting, so a path that cannot be written does not leave an orphan key.
    let mut file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("iotadb-mint-key: cannot create {out} (it must not exist): {e}");
            return ExitCode::from(1);
        }
    };
    let new = match store.create_with_meta(tenant, name, name, None, 1, meta) {
        Ok(k) => k,
        Err(e) => {
            let _ = std::fs::remove_file(out);
            eprintln!("iotadb-mint-key: cannot mint: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = file
        .write_all(new.key.as_bytes())
        .and_then(|()| file.sync_all())
    {
        eprintln!(
            "iotadb-mint-key: cannot write {out}: {e}; the key {} exists and must be revoked",
            new.id
        );
        return ExitCode::from(1);
    }
    println!(
        "minted key id {} for tenant {tenant} with scope {scope} -> {out}",
        new.id
    );
    ExitCode::SUCCESS
}
