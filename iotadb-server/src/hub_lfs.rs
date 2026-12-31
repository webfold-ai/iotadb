//! Git LFS basic transfer actions use the existing streaming blob face.
//! Short-lived, method/size/repository/digest-bound capabilities carry no Kleis key.
use iotadb::blob::BlobStore;
use ring::hmac;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub struct Lfs {
    origin: String,
    key: hmac::Key,
    pub store: BlobStore,
    pub max_bytes: u64,
}
static LFS: OnceLock<Lfs> = OnceLock::new();
const TTL: u64 = 900;

pub fn install(origin: String, store: BlobStore, max_bytes: u64) -> Result<(), &'static str> {
    let origin = origin.trim_end_matches('/');
    let authority = origin.strip_prefix("https://").or_else(|| origin.strip_prefix("http://127.0.0.1:")
        .filter(|p| p.parse::<u16>().is_ok())).ok_or("invalid Hub blob origin")?;
    if authority.is_empty() || !authority.bytes().all(|b| b.is_ascii_alphanumeric() || b".:-".contains(&b)) {
        return Err("invalid Hub blob origin");
    }
    let key = kleis::crypto::random_bytes(32).map_err(|_| "Hub blob random source failed")?;
    LFS.set(Lfs { origin: origin.to_owned(), key: hmac::Key::new(hmac::HMAC_SHA256, &key), store, max_bytes })
        .map_err(|_| "Hub blob already initialized")
}

pub fn active() -> Option<&'static Lfs> { LFS.get() }
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }
pub fn repo_id(org: &str, repo: &str) -> String { iotadb::sha256_bytes(format!("{org}/{repo}").as_bytes()) }
pub fn name(repo: &str, oid: &str) -> String { format!("hub-lfs/{repo}/{oid}") }
pub fn reserved(name: &str) -> bool { name == "hub-lfs" || name.starts_with("hub-lfs/") }
pub fn exists(lfs: &Lfs, repo: &str, oid: &str, size: u64) -> bool {
    lfs.store.stat(&name(repo, oid)).is_ok_and(|s| s.sha256 == oid && s.size == size)
}
fn message(method: &str, repo: &str, oid: &str, size: u64, expires: u64) -> String {
    format!("iotadb-lfs-v1/{method}/{repo}/{oid}/{size}/{expires}")
}
pub fn url(lfs: &Lfs, method: &str, repo: &str, oid: &str, size: u64) -> String {
    let expires = now() + TTL;
    let tag = hmac::sign(&lfs.key, message(method, repo, oid, size, expires).as_bytes());
    format!("{}/hub-lfs/{repo}/{oid}/{size}/{expires}/{}", lfs.origin, tag.as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>())
}
pub struct Ticket { pub name: String, pub oid: String, pub size: u64 }
pub fn ticket(method: &str, target: &str) -> Option<Ticket> {
    let lfs = active()?;
    let parts: Vec<_> = target.strip_prefix("/hub-lfs/")?.split('/').collect();
    let [repo, oid, size, expires, tag] = parts.as_slice() else { return None };
    if ![repo, oid, tag].iter().all(|v| crate::hub_api::hex(v)) { return None; }
    let (size, expires) = (size.parse::<u64>().ok()?, expires.parse::<u64>().ok()?);
    if size > lfs.max_bytes || expires < now() || expires > now() + TTL { return None; }
    let method = match method { "GET" | "HEAD" => "GET", "PUT" => "PUT", _ => return None };
    let bytes: Vec<u8> = (0..64).step_by(2).map(|i| u8::from_str_radix(&tag[i..i+2], 16)).collect::<Result<_,_>>().ok()?;
    hmac::verify(&lfs.key, message(method, repo, oid, size, expires).as_bytes(), &bytes).ok()?;
    Some(Ticket { name: name(repo, oid), oid: oid.to_string(), size })
}
