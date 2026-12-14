//! Write a credential store with kleis, then read it back with `reference-cli db kv get` — proving the
//! store IS iotadb's .kvlog (the "into iotadb" claim), not a private format.
use kleis::CredentialStore;
fn main() {
    let dir = ".scratch/credb";
    let _ = std::fs::remove_dir_all(dir);
    let mut s = CredentialStore::open(dir).unwrap();
    let nk = s.create("acme", "acme", "ci", None, 1000).unwrap();
    s.grant("acme", &nk.id, "deploy:write").unwrap();
    println!("id={}", nk.id);
    println!(
        "rel key=acme:key:{}#perm  (iota should read 'deploy:write')",
        nk.id
    );
    println!("dir={dir}  (db=.scratch/credb, colls: keys/rel/rl)");
}
