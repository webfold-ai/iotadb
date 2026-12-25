//! Operator-attested review identities and narrow live read grants.
//! The parent holds an inherited socketpair. There is no listening socket,
//! public control route or second handle to the Kleis directory.

use crate::face_auth::AuthMode;
use iotadb::memory::review::component;
use kleis::CredentialStore;
use std::io;
use std::sync::{Arc, Mutex};

type Store = Arc<Mutex<CredentialStore>>;
const BINDING: &str = "review_nexus";
const MODE: (&str, &str, &str) = ("review:nexus", "requires", "operator:binding");

fn required(store: &CredentialStore, tenant: &str) -> bool {
    store
        .rel_direct_subjects(tenant, MODE.0, MODE.1)
        .any(|member| member == MODE.2)
}

// Ok(None) is only for standalone review clients on a tenant that has never
// enabled Nexus. A missing, ambiguous or indirect identity fails closed.
pub(crate) fn binding(
    store: &CredentialStore,
    tenant: &str,
    account: &str,
) -> Result<Option<String>, ()> {
    if !required(store, tenant) {
        return Ok(None);
    }
    if !component(account) {
        return Err(());
    }
    let mut members = store.rel_direct_subjects(tenant, &format!("user:{account}"), BINDING);
    let id = members
        .next()
        .and_then(|m| m.strip_prefix("nexus:"))
        .ok_or(())?;
    if !component(id) || members.next().is_some() {
        return Err(());
    }
    Ok(Some(id.to_owned()))
}

/// Enable local administration only when explicitly configured by the supervisor.
/// Refuse a malformed or unsupported setup before opening any listener.
pub fn start(auth: &AuthMode, store: Option<&Store>) -> io::Result<()> {
    let Some(mode) = std::env::var_os("IOTADB_REVIEW_CONTROL") else {
        return Ok(());
    };
    match (mode.to_str(), auth, store) {
        #[cfg(target_os = "linux")]
        (Some("socketpair"), AuthMode::Kleis { dir, tenant }, Some(store)) if component(tenant) => {
            local::attach(dir, tenant, store.clone())
        }
        _ => Err(io::Error::other(
            "expected Linux socketpair and a Kleis tenant",
        )),
    }
}

#[cfg(target_os = "linux")]
mod local {
    use super::*;
    use iotadb::memory::review::valid_repo;
    use kleis::AccountState;
    use serde::Deserialize;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    #[derive(Deserialize)]
    struct Command {
        tenant: String,
        account: String,
        #[serde(flatten)]
        change: Change,
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    enum Change {
        Bind { nexus_user_id: String },
        GrantRepoRead { repo: String },
        RevokeRepoRead { repo: String },
        GrantPageRead { workspace: String, page: String },
        RevokePageRead { workspace: String, page: String },
    }

    fn apply(
        store: &mut CredentialStore,
        tenant: &str,
        command: Command,
    ) -> Result<(), &'static str> {
        use Change::*;
        let Command {
            tenant: requested,
            account,
            change,
        } = command;
        if tenant != requested
            || !component(&account)
            || store.account_state(tenant, &account) != AccountState::Active
        {
            return Err("invalid");
        }
        let subject = format!("user:{account}");
        let grant = matches!(change, GrantRepoRead { .. } | GrantPageRead { .. });
        let object = match change {
            Bind { nexus_user_id } => {
                if !component(&nexus_user_id) {
                    return Err("invalid");
                }
                let member = format!("nexus:{nexus_user_id}");
                // Serialize the uniqueness check and the single durable tuple
                // write. A retry may attest the same pair, never replace it.
                if store
                    .rel_direct_subjects(tenant, &subject, BINDING)
                    .any(|m| m != member)
                    || store.list_accounts(tenant).iter().any(|other| {
                        other != &account
                            && store
                                .rel_direct_subjects(tenant, &format!("user:{other}"), BINDING)
                                .any(|m| m == member)
                    })
                {
                    return Err("conflict");
                }
                return store
                    .rel_write(tenant, &subject, BINDING, &member)
                    .map_err(|_| "storage");
            }
            GrantRepoRead { repo } | RevokeRepoRead { repo } if valid_repo(&repo) => {
                format!("repo:{repo}")
            }
            GrantPageRead { workspace, page } | RevokePageRead { workspace, page }
                if component(&workspace) && component(&page) =>
            {
                format!("oxynote:{workspace}:{page}")
            }
            _ => return Err("invalid"),
        };
        if !matches!(binding(store, tenant, &account), Ok(Some(_))) {
            return Err("unbound");
        }
        if grant {
            store
                .rel_write(tenant, &object, "read", &subject)
                .map_err(|_| "storage")?;
        } else {
            store
                .rel_delete(tenant, &object, "read", &subject)
                .map_err(|_| "storage")?;
            if store.rel_check(tenant, &object, "read", &subject) {
                return Err("still_granted");
            }
        }
        Ok(())
    }

    fn execute(store: &Store, tenant: &str, line: &[u8]) -> Result<(), &'static str> {
        let command = serde_json::from_slice(line).map_err(|_| "invalid")?;
        let mut guard = store.lock().map_err(|_| "storage")?;
        apply(&mut guard, tenant, command)
    }

    async fn serve(socket: UnixStream, tenant: String, store: Store) -> io::Result<()> {
        let mut channel = BufReader::new(socket);
        let mut line = Vec::new();
        loop {
            line.clear();
            let count = (&mut channel)
                .take(4097)
                .read_until(b'\n', &mut line)
                .await?;
            if count == 0 || count > 4096 || !line.ends_with(b"\n") {
                // The original inherited stdin is still open. Signal EOF to
                // the supervisor even when we discard an oversized frame.
                return channel.get_mut().shutdown().await;
            }
            let reply = match execute(&store, &tenant, &line) {
                Ok(()) => serde_json::json!({"ok":true}),
                Err(kind) => serde_json::json!({"ok":false,"error":kind}),
            };
            channel
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await?;
        }
    }

    pub(super) fn attach(dir: &str, tenant: &str, store: Store) -> io::Result<()> {
        let fd = io::stdin().as_fd().try_clone_to_owned()?;
        let socket = std::os::unix::net::UnixStream::from(fd);
        if !socket.local_addr()?.is_unnamed() || !socket.peer_addr()?.is_unnamed() {
            return Err(io::Error::other("expected an unnamed socketpair"));
        }
        socket.set_nonblocking(true)?;
        let socket = UnixStream::from_std(socket)?;
        if socket.peer_cred()?.uid() != std::fs::metadata(dir)?.uid() {
            return Err(io::Error::other("supervisor must own the Kleis directory"));
        }
        // The tenant stays restricted even on EOF or an unsupervised restart.
        {
            let mut keys = store
                .lock()
                .map_err(|_| io::Error::other("Kleis unavailable"))?;
            if !required(&keys, tenant) {
                keys.rel_write(tenant, MODE.0, MODE.1, MODE.2)?;
            }
        }
        let tenant = tenant.to_owned();
        tokio::spawn(async move {
            let _ = serve(socket, tenant, store).await;
            eprintln!("iotadb-server: review supervisor disconnected, grants unchanged");
        });
        Ok(())
    }
}
