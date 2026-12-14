//! Seed an account into a kleis store dir (so the OIDC server has a user to log in).
use kleis::CredentialStore;
fn main() {
    let dir = std::env::args()
        .nth(1)
        .unwrap_or_else(|| ".scratch/oidclive".into());
    let mut s = CredentialStore::open(&dir).unwrap();
    s.create_account(
        "default",
        "alice",
        "hunter2",
        "alice@example.com",
        "Alice Smith",
    )
    .unwrap();
    s.add_member("default", "admins", "alice").unwrap();
    println!("seeded alice in {dir}");
}
