//! `POST /v1/keys.resolve`: the platform-internal "which tenant owns this key?". Authenticated by a
//! service token that is not any tenant root, disabled (404) without one, `verifyKey`'s rules and
//! rate limit, tenant taken from the stored key only, bounded input, and an enumeration brake.

mod common;

use common::*;
use kleis::json::{parse, Json};
use kleis::wire::{read_request, Request, ResolveGate, Response, MIN_SERVICE_TOKEN_LEN};
use kleis::CredentialStore;
use std::io::{Read, Write};

const SVC: &str = "svc-token-0123456789abcdef0123456789abcdef";

fn req(method: &str, path: &str, bearer: Option<&str>, body: &str) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        headers: bearer
            .map(|b| vec![("Authorization".to_string(), format!("Bearer {b}"))])
            .unwrap_or_default(),
        body: body.into(),
    }
}

fn gate() -> ResolveGate {
    ResolveGate::new(SVC, 300).unwrap()
}

fn resolve(
    s: &mut CredentialStore,
    g: &mut ResolveGate,
    bearer: Option<&str>,
    body: &str,
    now: u64,
) -> Response {
    handle_with(
        s,
        "rootA",
        g,
        &req("POST", "/v1/keys.resolve", bearer, body),
        now,
    )
}

fn resolve_ok(s: &mut CredentialStore, g: &mut ResolveGate, body: &str, now: u64) -> (u16, Json) {
    let r = resolve(s, g, Some(SVC), body, now);
    (r.status, parse(&r.body).expect("json"))
}

fn text(v: &Json, k: &str) -> Option<String> {
    v.get(k).and_then(Json::as_str).map(str::to_string)
}

fn flag(v: &Json, k: &str) -> Option<bool> {
    match v.get(k) {
        Some(Json::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn create(s: &mut CredentialStore, root: &str, body: &str, now: u64) -> (String, String) {
    let r = handle(
        s,
        root,
        &req("POST", "/v1/keys.createKey", Some(root), body),
        now,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let v = parse(&r.body).unwrap();
    (text(&v, "key").unwrap(), text(&v, "keyId").unwrap())
}

fn kbody(key: &str) -> String {
    format!(r#"{{"key":"{key}"}}"#)
}

// ── disabled by default, and who can open it ───────────────────────────────────────────────────────

#[test]
fn the_route_is_off_unless_a_service_token_is_configured() {
    let d = TempDir::new("rs-off");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (key, _) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    let unknown = handle(&mut s, "rootA", &req("POST", "/v1/nothing", None, ""), 0);
    // plain `handle` has no such route at all
    let r = handle(
        &mut s,
        "rootA",
        &req("POST", "/v1/keys.resolve", Some(SVC), &kbody(&key)),
        0,
    );
    assert_eq!((r.status, &r.body), (404, &unknown.body));
    // a disabled gate answers identically, whatever the caller presents (even a tenant root)
    let mut off = ResolveGate::disabled();
    assert!(!off.enabled());
    for bearer in [Some(SVC), Some("rootA"), None] {
        let r = resolve(&mut s, &mut off, bearer, &kbody(&key), 0);
        assert_eq!((r.status, &r.body), (404, &unknown.body), "{bearer:?}");
    }
    // and enabling it is what turns it on
    assert_eq!(resolve_ok(&mut s, &mut gate(), &kbody(&key), 0).0, 200);
}

#[test]
fn only_the_service_token_opens_resolve_and_it_opens_nothing_else() {
    let d = TempDir::new("rs-auth");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (key, _) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    let mut g = gate();
    for bearer in [
        None,
        Some(""),
        Some("rootA"),
        Some("nope"),
        Some(&SVC[..SVC.len() - 1]),
        Some("svc-token-0123456789abcdef0123456789abcdeff"),
    ] {
        let r = resolve(&mut s, &mut g, bearer, &kbody(&key), 0);
        assert_eq!(r.status, 401, "{bearer:?}: {}", r.body);
        assert!(!r.body.contains(&key));
    }
    // not even a malformed Authorization scheme
    let mut raw = req("POST", "/v1/keys.resolve", None, &kbody(&key));
    raw.headers
        .push(("Authorization".into(), format!("Basic {SVC}")));
    assert_eq!(handle_with(&mut s, "rootA", &mut g, &raw, 0).status, 401);
    // the service token is not a tenant root: every Unkey/Vault route refuses it
    for (m, p) in [
        ("POST", "/v1/keys.createKey"),
        ("POST", "/v1/keys.verifyKey"),
        ("POST", "/v1/keys.listKeys"),
        ("POST", "/v1/keys.deleteKey"),
        ("GET", "/v1/sys/kleis-status"),
    ] {
        let r = handle_with(
            &mut s,
            "rootA",
            &mut g,
            &req(m, p, Some(SVC), &kbody(&key)),
            0,
        );
        assert_eq!(r.status, 401, "{p}");
    }
    // other methods on the path are not the route
    let r = handle_with(
        &mut s,
        "rootA",
        &mut g,
        &req("GET", "/v1/keys.resolve", Some(SVC), ""),
        0,
    );
    assert_eq!(r.status, 404);
    // and the right token works
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&key), 0).0, 200);
}

// ── tenant correctness ─────────────────────────────────────────────────────────────────────────────

#[test]
fn the_tenant_comes_from_the_stored_key_and_nothing_in_the_request() {
    let d = TempDir::new("rs-tenant");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (ka, ida) = create(
        &mut s,
        "rootA",
        r#"{"ownerId":"acme","name":"ci-a","ttl":1000,"meta":{"ownerSub":"user-a","scopes":["events.read","events.write"]}}"#,
        10,
    );
    let (kb, idb) = create(
        &mut s,
        "rootB",
        r#"{"ownerId":"globex","name":"ci-b","meta":{"scopes":["events.read"]}}"#,
        10,
    );
    let mut g = gate();

    let (st, a) = resolve_ok(&mut s, &mut g, &kbody(&ka), 20);
    assert_eq!(st, 200);
    assert_eq!(flag(&a, "valid"), Some(true));
    assert_eq!(text(&a, "tenant").as_deref(), Some("rootA"));
    assert_eq!(text(&a, "keyId"), Some(ida));
    assert_eq!(text(&a, "ownerId").as_deref(), Some("acme"));
    assert_eq!(text(&a, "ownerSub").as_deref(), Some("user-a"));
    assert_eq!(text(&a, "name").as_deref(), Some("ci-a"));
    assert_eq!(
        a.get("expires").and_then(Json::as_u64),
        Some(1_010_000),
        "unix ms"
    );
    let Some(Json::Arr(sc)) = a.get("scopes") else {
        panic!("scopes")
    };
    assert_eq!(
        sc.iter().filter_map(Json::as_str).collect::<Vec<_>>(),
        ["events.read", "events.write"]
    );
    assert_eq!(a.get("ratelimit"), Some(&Json::Null));
    assert!(a.get("epoch").is_some());

    let (_, b) = resolve_ok(&mut s, &mut g, &kbody(&kb), 20);
    assert_eq!(text(&b, "tenant").as_deref(), Some("rootB"));
    assert_eq!(text(&b, "keyId"), Some(idb));
    // owner_sub defaults to ownerId when the key names none
    assert_eq!(text(&b, "ownerSub").as_deref(), Some("globex"));

    // a request that tries to name (or switch) the tenant gets the stored one
    for extra in [
        r#","tenant":"rootB""#,
        r#","tenantId":"rootB""#,
        r#","ownerId":"globex""#,
    ] {
        let (_, v) = resolve_ok(&mut s, &mut g, &format!(r#"{{"key":"{ka}"{extra}}}"#), 20);
        assert_eq!(text(&v, "tenant").as_deref(), Some("rootA"), "{extra}");
    }
    // the answer never carries the key material (valid and refused alike)
    let r = resolve(&mut s, &mut g, Some(SVC), &kbody(&ka), 20);
    assert!(!r.body.contains(&ka));
    s.revoke("rootA", &text(&a, "keyId").unwrap()).unwrap();
    let r = resolve(&mut s, &mut g, Some(SVC), &kbody(&ka), 20);
    assert!(!r.body.contains(&ka));
    let r = resolve(&mut s, &mut g, Some(SVC), &kbody("tc_unknown"), 20);
    assert!(!r.body.contains("tc_unknown"));
}

// ── verifyKey's rules, with reason codes ───────────────────────────────────────────────────────────

#[test]
fn reason_codes_for_every_way_a_key_stops_being_valid() {
    let d = TempDir::new("rs-reasons");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.create_account("rootA", "alice", "pw", "", "").unwrap();
    let mut g = gate();
    let code = |s: &mut CredentialStore, g: &mut ResolveGate, key: &str, now: u64| {
        let (st, v) = resolve_ok(s, g, &kbody(key), now);
        assert_eq!(flag(&v, "valid"), Some(false));
        assert!(v.get("tenant").is_none(), "a refused key reveals no tenant");
        (st, text(&v, "code").unwrap())
    };
    assert_eq!(
        code(&mut s, &mut g, "tc_nope", 0),
        (200, "NOT_FOUND".into())
    );

    let (k, id) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    s.revoke("rootA", &id).unwrap();
    assert_eq!(code(&mut s, &mut g, &k, 0), (200, "REVOKED".into()));

    let (k, _) = create(&mut s, "rootA", r#"{"ownerId":"o","ttl":10}"#, 0);
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&k), 9).0, 200);
    assert_eq!(code(&mut s, &mut g, &k, 10), (200, "EXPIRED".into()));

    let (k, _) = create(
        &mut s,
        "rootA",
        r#"{"ownerId":"o","meta":{"ownerSub":"alice","accountBound":true}}"#,
        0,
    );
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&k), 0).0, 200);
    s.disable_account("rootA", "alice").unwrap();
    assert_eq!(
        code(&mut s, &mut g, &k, 0),
        (200, "ACCOUNT_INACTIVE".into())
    );
}

#[test]
fn scopes_are_all_required_and_malformed_scope_lists_are_refused_not_ignored() {
    let d = TempDir::new("rs-scopes");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (k, id) = create(
        &mut s,
        "rootA",
        r#"{"ownerId":"o","meta":{"scopes":["events.read","events.write"]}}"#,
        0,
    );
    let mut g = gate();
    let with = |sc: &str| format!(r#"{{"key":"{k}","scopes":{sc}}}"#);

    for ok in [
        r#"[]"#,
        "null",
        r#"["events.read"]"#,
        r#"["events.write","events.read"]"#,
    ] {
        assert_eq!(resolve_ok(&mut s, &mut g, &with(ok), 0).0, 200, "{ok}");
    }
    // one missing scope denies the whole request, 403, naming the tenant/key (not the key material)
    let (st, v) = resolve_ok(
        &mut s,
        &mut g,
        &with(r#"["events.read","events.delete"]"#),
        0,
    );
    assert_eq!(st, 403);
    assert_eq!(flag(&v, "valid"), Some(false));
    assert_eq!(
        text(&v, "code").as_deref(),
        Some("INSUFFICIENT_PERMISSIONS")
    );
    assert_eq!(
        (text(&v, "tenant").as_deref(), text(&v, "keyId")),
        (Some("rootA"), Some(id.clone()))
    );
    // no wildcard / prefix matching
    assert_eq!(
        resolve_ok(&mut s, &mut g, &with(r#"["events.*"]"#), 0).0,
        403
    );
    assert_eq!(resolve_ok(&mut s, &mut g, &with(r#"["events"]"#), 0).0, 403);
    // a scope granted through the policy graph counts, as in verifyKey
    s.grant("rootA", &id, "events.delete").unwrap();
    assert_eq!(
        resolve_ok(&mut s, &mut g, &with(r#"["events.delete"]"#), 0).0,
        200
    );
    // malformed lists: a dropped entry would weaken the check, so they are 400s
    let many: Vec<String> = (0..17).map(|i| format!("\"s{i}\"")).collect();
    let long = format!("[\"{}\"]", "x".repeat(129));
    for bad in [
        r#"["events.read",5]"#.to_string(),
        r#"[null]"#.to_string(),
        r#"[[]]"#.to_string(),
        r#"[""]"#.to_string(),
        r#""events.read""#.to_string(),
        r#"{"a":"b"}"#.to_string(),
        r#"true"#.to_string(),
        format!("[{}]", many.join(",")),
        long,
    ] {
        assert_eq!(
            resolve_ok(&mut s, &mut g, &with(&bad), 0).0,
            400,
            "{bad:.40}"
        );
    }
    // exactly at the bounds is fine
    let sixteen: Vec<String> = (0..16).map(|_| "\"events.read\"".to_string()).collect();
    assert_eq!(
        resolve_ok(
            &mut s,
            &mut g,
            &with(&format!("[{}]", sixteen.join(","))),
            0
        )
        .0,
        200
    );
}

#[test]
fn the_per_key_rate_limit_is_the_same_budget_as_verify_key() {
    let d = TempDir::new("rs-rl");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (k, _) = create(
        &mut s,
        "rootA",
        r#"{"ownerId":"o","ratelimit":{"tokens":3,"refillRate":3,"refillInterval":60}}"#,
        0,
    );
    let mut g = gate();
    let (st, v) = resolve_ok(&mut s, &mut g, &kbody(&k), 120);
    assert_eq!(st, 200);
    let rl = v.get("ratelimit").unwrap();
    assert_eq!(rl.get("remaining").and_then(Json::as_u64), Some(2));
    assert_eq!(rl.get("limit").and_then(Json::as_u64), Some(3));
    assert_eq!(rl.get("reset").and_then(Json::as_u64), Some(180_000));
    // a verifyKey call spends from the same window
    let vr = handle(
        &mut s,
        "rootA",
        &req("POST", "/v1/keys.verifyKey", Some("rootA"), &kbody(&k)),
        121,
    );
    assert_eq!(vr.status, 200);
    let (st, v) = resolve_ok(&mut s, &mut g, &kbody(&k), 122);
    assert_eq!(
        (
            st,
            v.get("ratelimit")
                .unwrap()
                .get("remaining")
                .and_then(Json::as_u64)
        ),
        (200, Some(0))
    );
    let (st, v) = resolve_ok(&mut s, &mut g, &kbody(&k), 130);
    assert_eq!(st, 429);
    assert_eq!(
        (flag(&v, "valid"), text(&v, "code").as_deref()),
        (Some(false), Some("RATE_LIMITED"))
    );
    assert_eq!(v.get("retryAfter").and_then(Json::as_u64), Some(50));
    // and the other way round: verifyKey is limited by what resolve spent
    let vr = handle(
        &mut s,
        "rootA",
        &req("POST", "/v1/keys.verifyKey", Some("rootA"), &kbody(&k)),
        131,
    );
    assert_eq!(vr.status, 429);
    // the next window starts fresh
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&k), 180).0, 200);
    // a scope-denied resolve does not burn tokens (checked before the limiter, as in verifyKey)
    let (k2, _) = create(
        &mut s,
        "rootA",
        r#"{"ownerId":"o","ratelimit":{"tokens":1,"refillInterval":60}}"#,
        0,
    );
    for _ in 0..3 {
        assert_eq!(
            resolve_ok(
                &mut s,
                &mut g,
                &format!(r#"{{"key":"{k2}","scopes":["x"]}}"#),
                0
            )
            .0,
            403
        );
    }
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&k2), 0).0, 200);
}

// ── bounds ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn request_shape_and_size_are_bounded_before_anything_is_looked_up() {
    let d = TempDir::new("rs-bounds");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (k, _) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    let mut g = gate();
    assert_eq!(
        resolve(&mut s, &mut g, Some(SVC), &"x".repeat(4097), 0).status,
        413
    );
    assert_eq!(
        resolve(
            &mut s,
            &mut g,
            Some(SVC),
            &format!(r#"{{"key":"{k}","pad":"{}"}}"#, "x".repeat(4100)),
            0
        )
        .status,
        413
    );
    // size is only checked for an authenticated caller (a stranger gets 401, not a size oracle)
    assert_eq!(
        resolve(&mut s, &mut g, Some("wrong"), &"x".repeat(5000), 0).status,
        401
    );
    for bad in [
        "".to_string(),
        "not json".to_string(),
        "[]".to_string(),
        "\"key\"".to_string(),
        "{}".to_string(),
        r#"{"key":""}"#.to_string(),
        r#"{"key":5}"#.to_string(),
        r#"{"key":null}"#.to_string(),
        format!(r#"{{"key":"{}"}}"#, "k".repeat(513)),
        "[".repeat(4000),
        format!("{{\"key\":{}}}", "[".repeat(2000)),
    ] {
        assert_eq!(
            resolve(&mut s, &mut g, Some(SVC), &bad, 0).status,
            400,
            "{bad:.30}"
        );
    }
    // 512 bytes is the longest accepted key (unknown, so 200 NOT_FOUND)
    assert_eq!(
        resolve(
            &mut s,
            &mut g,
            Some(SVC),
            &format!(r#"{{"key":"{}"}}"#, "k".repeat(512)),
            0
        )
        .status,
        200
    );
}

// ── the enumeration brake ──────────────────────────────────────────────────────────────────────────

#[test]
fn unknown_keys_are_throttled_but_real_keys_are_always_answered() {
    let d = TempDir::new("rs-brake");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let (good, _) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    let (dead, id) = create(&mut s, "rootA", r#"{"ownerId":"o"}"#, 0);
    s.revoke("rootA", &id).unwrap();
    let mut g = ResolveGate::new(SVC, 3).unwrap();
    // 3 NOT_FOUND per minute, then 429 RESOLVE_THROTTLED instead of a verdict
    for i in 0..3 {
        let (st, v) = resolve_ok(&mut s, &mut g, &kbody(&format!("tc_guess{i}")), 65);
        assert_eq!((st, text(&v, "code").as_deref()), (200, Some("NOT_FOUND")));
    }
    let (st, v) = resolve_ok(&mut s, &mut g, &kbody("tc_guess9"), 70);
    assert_eq!(
        (st, flag(&v, "valid"), text(&v, "code").as_deref()),
        (429, Some(false), Some("RESOLVE_THROTTLED"))
    );
    assert_eq!(v.get("retryAfter").and_then(Json::as_u64), Some(50));
    // a flood of guesses cannot lock out a real key, valid or revoked
    for _ in 0..5 {
        assert_eq!(resolve_ok(&mut s, &mut g, &kbody(&good), 70).0, 200);
        let (st, v) = resolve_ok(&mut s, &mut g, &kbody(&dead), 70);
        assert_eq!((st, text(&v, "code").as_deref()), (200, Some("REVOKED")));
        assert_eq!(resolve_ok(&mut s, &mut g, &kbody("tc_guess9"), 70).0, 429);
    }
    // an unauthenticated or malformed request does not spend the budget
    assert_eq!(
        resolve(&mut s, &mut g, Some("wrong"), &kbody("tc_x"), 125).status,
        401
    );
    assert_eq!(resolve(&mut s, &mut g, Some(SVC), "{}", 125).status, 400);
    // the next window resets it
    assert_eq!(resolve_ok(&mut s, &mut g, &kbody("tc_guess9"), 120).0, 200);
    // a budget of zero answers no unknown key at all
    let mut z = ResolveGate::new(SVC, 0).unwrap();
    assert_eq!(resolve_ok(&mut s, &mut z, &kbody("tc_a"), 0).0, 429);
    assert_eq!(resolve_ok(&mut s, &mut z, &kbody(&good), 0).0, 200);
}

// ── the gate itself ────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_service_token_is_validated_and_never_printed() {
    assert!(ResolveGate::new(&"a".repeat(MIN_SERVICE_TOKEN_LEN - 1), 1).is_err());
    assert!(ResolveGate::new(&"a".repeat(MIN_SERVICE_TOKEN_LEN), 1).is_ok());
    assert!(ResolveGate::new(&format!("{} {}", "a".repeat(20), "b".repeat(20)), 1).is_err());
    assert!(ResolveGate::new(&format!("{}\n", "a".repeat(40)), 1).is_err());
    assert!(ResolveGate::new(&format!("{}é", "a".repeat(40)), 1).is_err());
    let g = gate();
    let dbg = format!("{g:?}");
    assert!(!dbg.contains(SVC) && !dbg.contains("svc-token"), "{dbg}");
    assert!(
        g.token_equals(SVC)
            && !g.token_equals("rootA")
            && !ResolveGate::disabled().token_equals("")
    );
}

#[cfg(unix)]
#[test]
fn the_token_file_must_be_owner_only_and_sane() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("rs-file");
    let write = |name: &str, mode: u32, content: &[u8]| {
        let p = d.join(name);
        std::fs::write(&p, content).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    };
    let ok = write("ok", 0o600, format!("{SVC}\n").as_bytes());
    let g = ResolveGate::from_file(&ok, 1).unwrap();
    assert!(
        g.token_equals(SVC),
        "a trailing newline is trimmed, nothing else"
    );
    assert!(
        ResolveGate::from_file(&write("crlf", 0o600, format!("{SVC}\r\n").as_bytes()), 1)
            .unwrap()
            .token_equals(SVC)
    );
    assert!(ResolveGate::from_file(&write("ro", 0o400, SVC.as_bytes()), 1).is_ok());
    for mode in [0o644, 0o640, 0o604, 0o660, 0o666, 0o700 | 0o007] {
        let e = ResolveGate::from_file(&write("loose", mode, SVC.as_bytes()), 1).unwrap_err();
        assert!(e.contains("0600") && !e.contains(SVC), "{mode:o}: {e}");
    }
    assert!(
        ResolveGate::from_file(&write("two", 0o600, format!("{SVC}\n\n").as_bytes()), 1).is_err()
    );
    assert!(ResolveGate::from_file(&write("short", 0o600, b"abc"), 1).is_err());
    assert!(ResolveGate::from_file(&write("empty", 0o600, b""), 1).is_err());
    let e = ResolveGate::from_file(&write("big", 0o600, &vec![b'a'; 1025]), 1).unwrap_err();
    assert!(e.contains("1 KiB"), "{e}");
    assert!(ResolveGate::from_file(&d.join("missing"), 1).is_err());
    assert!(
        ResolveGate::from_file(d.path(), 1).is_err(),
        "a directory is not a token"
    );
}

// ── reading a request off a socket ─────────────────────────────────────────────────────────────────

/// A reader that hands out the bytes in fixed-size pieces (a client writing headers and body apart).
struct Pieces(Vec<Vec<u8>>);
impl Read for Pieces {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.0.is_empty() {
            return Ok(0);
        }
        let p = self.0.remove(0);
        out[..p.len()].copy_from_slice(&p);
        Ok(p.len())
    }
}

#[test]
fn read_request_waits_for_the_whole_body_and_bounds_everything() {
    let body = r#"{"key":"abc"}"#;
    let head = format!(
        "POST /v1/keys.resolve HTTP/1.1\r\nHost: x\r\ncontent-LENGTH: {}\r\n\r\n",
        body.len()
    );
    // headers and body in separate reads, and the body itself split
    let mut r = Pieces(vec![
        head.clone().into_bytes(),
        body.as_bytes()[..5].to_vec(),
        body.as_bytes()[5..].to_vec(),
    ]);
    let raw = read_request(&mut r, 65536).unwrap().unwrap();
    assert_eq!(Request::parse(&raw).unwrap().body, body);
    // bytes beyond Content-Length are not part of the request
    let mut r = Pieces(vec![format!("{head}{body}EXTRA").into_bytes()]);
    assert_eq!(
        Request::parse(&read_request(&mut r, 65536).unwrap().unwrap())
            .unwrap()
            .body,
        body
    );
    // no body, no Content-Length
    let mut r = Pieces(vec![
        b"GET /v1/sys/seal-status HTTP/1.1\r\nHost: x\r\n\r\n".to_vec()
    ]);
    assert!(read_request(&mut r, 65536).unwrap().is_some());
    // peer closes before the body completes; malformed length; too large; never-ending header
    let mut r = Pieces(vec![head.clone().into_bytes(), b"{\"k".to_vec()]);
    assert!(read_request(&mut r, 65536).unwrap().is_none());
    let mut r = Pieces(vec![
        b"POST / HTTP/1.1\r\nContent-Length: nope\r\n\r\n".to_vec()
    ]);
    assert!(read_request(&mut r, 65536).unwrap().is_none());
    let mut r = Pieces(vec![
        b"POST / HTTP/1.1\r\nContent-Length: 99999999999999999999999\r\n\r\n".to_vec(),
    ]);
    assert!(read_request(&mut r, 65536).unwrap().is_none());
    let mut r = Pieces(vec![format!(
        "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
        70000
    )
    .into_bytes()]);
    assert!(read_request(&mut r, 65536).unwrap().is_none());
    let mut r = Pieces((0..40).map(|_| vec![b'a'; 4096]).collect());
    assert!(read_request(&mut r, 65536).unwrap().is_none());
}

// ── the real server ────────────────────────────────────────────────────────────────────────────────

#[cfg(unix)]
mod server {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    fn free_port() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn token_file(d: &TempDir, name: &str, mode: u32, content: &str) -> std::path::PathBuf {
        let p = d.join(name);
        std::fs::write(&p, content).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    /// Kills the server when dropped, so a failing assertion cannot leak a listening process.
    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A `0600` roots file mapping `tok` to tenant `tenant`.
    fn roots_file(d: &TempDir, tenant: &str, tok: &str) -> std::path::PathBuf {
        token_file(
            d,
            "roots",
            0o600,
            &format!(
                "# test roots\n{tenant} sha256:{}\n",
                kleis::sha256::sha256_hex(tok.as_bytes())
            ),
        )
    }

    fn start(d: &TempDir, port: u16, token_file: Option<&std::path::Path>) -> Server {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kleis"));
        c.args(["serve", &port.to_string(), d.join("data").to_str().unwrap()])
            .env("KLEIS_NO_ANCHOR", "1")
            .env("KLEIS_ROOTS_FILE", roots_file(d, "rootA", &tok_of("rootA")))
            .env_remove("KLEIS_SERVICE_TOKEN_FILE")
            .stderr(Stdio::piped());
        if let Some(f) = token_file {
            c.env("KLEIS_SERVICE_TOKEN_FILE", f);
        }
        Server(c.spawn().unwrap())
    }

    fn wait_listening(child: &mut Server) -> String {
        let mut lines = BufReader::new(child.0.stderr.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                lines.read_line(&mut line).unwrap() > 0,
                "server died before listening"
            );
            if line.contains("credential wire") {
                return line;
            }
        }
    }

    /// One request, headers and body written separately (as many HTTP clients do).
    fn call(port: u16, path: &str, bearer: &str, body: &str) -> (u16, Json) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).unwrap();
        sock.flush().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        sock.write_all(body.as_bytes()).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        let status = out.split_whitespace().nth(1).unwrap().parse().unwrap();
        let json = out
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .and_then(parse)
            .unwrap_or(Json::Null);
        (status, json)
    }

    #[test]
    fn the_binary_serves_resolve_only_when_configured_and_reads_split_requests() {
        let d = TempDir::new("rs-srv");
        std::fs::create_dir_all(d.join("data")).unwrap();
        let tf = token_file(&d, "svc", 0o600, &format!("{SVC}\n"));
        let port = free_port();
        let mut child = start(&d, port, Some(&tf));
        let line = wait_listening(&mut child);
        assert!(line.contains("keys.resolve ENABLED"), "{line}");

        let (st, created) = call(
            port,
            "/v1/keys.createKey",
            &tok_of("rootA"),
            r#"{"ownerId":"acme","meta":{"scopes":["events.read"]}}"#,
        );
        assert_eq!(st, 200);
        let key = text(&created, "key").unwrap();
        let (st, v) = call(
            port,
            "/v1/keys.resolve",
            SVC,
            &format!(r#"{{"key":"{key}","scopes":["events.read"]}}"#),
        );
        assert_eq!(st, 200);
        assert_eq!(text(&v, "tenant").as_deref(), Some("rootA"));
        // the tenant root does not open it; the service token does not create keys
        assert_eq!(
            call(port, "/v1/keys.resolve", &tok_of("rootA"), &kbody(&key)).0,
            401
        );
        assert_eq!(call(port, "/v1/keys.createKey", SVC, "{}").0, 401);
        let (st, v) = call(
            port,
            "/v1/keys.resolve",
            SVC,
            &format!(r#"{{"key":"{key}","scopes":["events.delete"]}}"#),
        );
        assert_eq!(
            (st, text(&v, "code").as_deref()),
            (403, Some("INSUFFICIENT_PERMISSIONS"))
        );
    }

    #[test]
    fn the_binary_leaves_resolve_disabled_without_a_token_file() {
        let d = TempDir::new("rs-srv-off");
        std::fs::create_dir_all(d.join("data")).unwrap();
        let port = free_port();
        let mut child = start(&d, port, None);
        let line = wait_listening(&mut child);
        assert!(line.contains("keys.resolve disabled"), "{line}");
        let (st, v) = call(port, "/v1/keys.resolve", SVC, r#"{"key":"tc_x"}"#);
        assert_eq!((st, text(&v, "error").as_deref()), (404, Some("no route")));
    }

    /// Run `kleis serve` expecting it to refuse to start; a server that keeps running is killed and reported.
    fn expect_refusal(d: &TempDir, root: &str, tf: &std::path::Path) -> String {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kleis"))
            .args(["serve", "0", d.join("data").to_str().unwrap()])
            .env("KLEIS_NO_ANCHOR", "1")
            .env("KLEIS_ROOTS_FILE", roots_file(d, "rootA", root))
            .env("KLEIS_SERVICE_TOKEN_FILE", tf)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let t0 = std::time::Instant::now();
        let status = loop {
            if let Some(st) = c.try_wait().unwrap() {
                break Some(st);
            }
            if t0.elapsed() > Duration::from_secs(10) {
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let Some(status) = status else {
            let _ = c.kill();
            let _ = c.wait();
            panic!("the server started although its service token configuration is invalid");
        };
        let mut err = String::new();
        c.stderr.take().unwrap().read_to_string(&mut err).unwrap();
        assert!(!status.success(), "{err}");
        err
    }

    #[test]
    fn the_binary_refuses_a_bad_service_token_configuration() {
        let d = TempDir::new("rs-srv-bad");
        std::fs::create_dir_all(d.join("data")).unwrap();
        let cases = [
            (token_file(&d, "loose", 0o644, SVC), "0600"),
            (token_file(&d, "short", 0o600, "tiny"), "at least"),
            (d.join("missing"), "cannot open"),
        ];
        for (tf, needle) in cases {
            let err = expect_refusal(&d, &tok_of("rootA"), &tf);
            assert!(
                err.contains(needle) && !err.contains(SVC),
                "{needle}: {err}"
            );
        }
        // service token == root token
        let tf = token_file(&d, "same", 0o600, SVC);
        let err = expect_refusal(&d, SVC, &tf);
        assert!(
            err.contains("must differ from every tenant root token"),
            "{err}"
        );
    }
}
