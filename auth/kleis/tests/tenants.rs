//! Tenant ids are identifiers, root tokens are secrets that map to them: `TenantRoots`, the wire built on
//! it, the service-authenticated issuance route (with its issuer-privilege rule), and the detection and
//! migration of stores written when the root token doubled as the tenant.

mod common;

use common::*;
use kleis::json::{parse, Json};
use kleis::wire::{
    handle, handle_with, refuse_legacy_store, valid_tenant_id, IssueGate, IssuePolicy, Request,
    ResolveGate, Response, ServiceGates, TenantRoots,
};
use kleis::{AdminAction, CredentialStore};

const ROOT_A: &str = "root-token-for-acme-0123456789abcdef0123456789abcdef";
const ROOT_B: &str = "root-token-for-globex-0123456789abcdef0123456789abcdef";
const SVC: &str = "svc-resolve-token-0123456789abcdef0123456789abcdef";
const ADM: &str = "svc-issue-token-0123456789abcdef0123456789abcdef";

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

fn vault(method: &str, path: &str, token: &str, body: &str) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        headers: vec![("X-Vault-Token".to_string(), token.to_string())],
        body: body.into(),
    }
}

fn roots() -> TenantRoots {
    let mut r = TenantRoots::new().with_reserved(["platform"]);
    r.add_token("acme", ROOT_A).unwrap();
    r.add_token("globex", ROOT_B).unwrap();
    r
}

fn gates(policy: IssuePolicy) -> ServiceGates {
    ServiceGates {
        resolve: ResolveGate::new(SVC, 300).unwrap(),
        issue: IssueGate::new(ADM, policy).unwrap(),
    }
}

fn policy() -> IssuePolicy {
    IssuePolicy {
        reserved_tenants: vec!["platform".into()],
        denied_scopes: vec!["events.residency.ack".into()],
        ..IssuePolicy::default()
    }
}

fn j(r: &Response) -> Json {
    parse(&r.body).unwrap_or(Json::Null)
}

fn text(v: &Json, k: &str) -> Option<String> {
    v.get(k).and_then(Json::as_str).map(str::to_string)
}

// ── tenant ids ─────────────────────────────────────────────────────────────────────────────────────

#[test]
fn tenant_ids_are_identifiers_not_tokens() {
    for ok in [
        "acme",
        "A",
        "a1",
        "tenant_one",
        "tenant-one",
        "0abc",
        &"a".repeat(64),
    ] {
        assert!(valid_tenant_id(ok), "{ok}");
    }
    for bad in [
        "",
        "-a",
        "_a",
        "a:b",
        "a|b",
        "a#b",
        "a b",
        "a\n",
        "a.b",
        "a/b",
        "é",
        &"a".repeat(65),
        "Bearer x",
        "a\0b",
        "a@b",
    ] {
        assert!(!valid_tenant_id(bad), "{bad:?}");
    }
    // the root-token shape (32+ chars with other punctuation) is not accidentally a tenant id
    assert!(!valid_tenant_id(ROOT_A.replace("-0", ".0").as_str()));
}

#[test]
fn roots_reject_everything_that_would_re_create_the_legacy_model() {
    let mut r = TenantRoots::new().with_reserved(["platform"]);
    assert!(r.add_token("acme", ROOT_A).is_ok());
    // short, spaced, control-char tokens
    for bad in [
        "short",
        &"x".repeat(31),
        "has space in it 0123456789abcdef0123456789abcdef",
        "tab\t0123456789abcdef0123456789abcdef",
    ] {
        assert!(r.add_token("other", bad).is_err(), "{bad:?}");
    }
    // invalid / reserved tenant ids
    assert!(r.add_token("a:b", ROOT_B).is_err());
    assert!(r.add_token("", ROOT_B).is_err());
    let e = r.add_token("platform", ROOT_B).unwrap_err();
    assert!(e.contains("reserved") && !e.contains(ROOT_B), "{e}");
    // the same token twice, even under another tenant
    assert!(r.add_token("globex", ROOT_A).is_err());
    // a token that IS its tenant id (the legacy model)
    let secretish = "a".repeat(40);
    let e = r.add_token(&secretish, &secretish).unwrap_err();
    assert!(e.contains("not secrets"), "{e}");
    assert_eq!(r.len(), 1);
    // a rotation overlap (two roots, one tenant) is fine
    r.add_token("acme", ROOT_B).unwrap();
    assert_eq!((r.len(), r.tenants()), (2, vec!["acme"]));
}

#[test]
fn authenticate_maps_exactly_the_configured_tokens() {
    let r = roots();
    assert_eq!(r.authenticate(Some(ROOT_A)), Some("acme"));
    assert_eq!(r.authenticate(Some(ROOT_B)), Some("globex"));
    for bad in [
        None,
        Some(""),
        Some("acme"),
        Some("globex"),
        Some(&ROOT_A[..ROOT_A.len() - 1]),
        Some(&ROOT_A[1..]),
        Some("root-token-for-acme-0123456789abcdef0123456789abcdeF"),
    ] {
        assert_eq!(r.authenticate(bad), None, "{bad:?}");
    }
    assert!(
        TenantRoots::new().authenticate(Some(ROOT_A)).is_none(),
        "no roots authenticate nothing"
    );
    // Debug never shows a token or a digest
    let dbg = format!("{r:?}");
    assert!(
        !dbg.contains(ROOT_A) && !dbg.contains(&kleis::sha256::sha256_hex(ROOT_A.as_bytes())),
        "{dbg}"
    );
}

#[test]
fn the_roots_file_holds_digests_and_is_validated() {
    use std::os::unix::fs::PermissionsExt;
    let d = TempDir::new("roots-file");
    let dig = |t: &str| kleis::sha256::sha256_hex(t.as_bytes());
    let write = |name: &str, mode: u32, body: &str| {
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    };
    let good = write(
        "good",
        0o600,
        &format!(
            "# comment\n\nacme sha256:{}\nglobex   sha256:{}\n",
            dig(ROOT_A),
            dig(ROOT_B)
        ),
    );
    let r = TenantRoots::from_file(&good, &[]).unwrap();
    assert_eq!(
        (r.authenticate(Some(ROOT_A)), r.authenticate(Some(ROOT_B))),
        (Some("acme"), Some("globex"))
    );
    // permissions, shape, plaintext tokens, duplicates, reserved
    let loose = write("loose", 0o644, &format!("acme sha256:{}\n", dig(ROOT_A)));
    assert!(TenantRoots::from_file(&loose, &[])
        .unwrap_err()
        .contains("0600"));
    for (name, body, needle) in [
        ("plain", format!("acme {ROOT_A}\n"), "sha256:"),
        ("short", "acme sha256:abcd\n".to_string(), "64 hex"),
        (
            "nohex",
            format!("acme sha256:{}\n", "z".repeat(64)),
            "64 hex",
        ),
        (
            "three",
            format!("acme sha256:{} extra\n", dig(ROOT_A)),
            "expected",
        ),
        (
            "dup",
            format!("acme sha256:{0}\nglobex sha256:{0}\n", dig(ROOT_A)),
            "twice",
        ),
        (
            "badid",
            format!("a:b sha256:{}\n", dig(ROOT_A)),
            "valid tenant id",
        ),
        (
            "self",
            format!("{0} sha256:{1}\n", "a".repeat(40), dig(&"a".repeat(40))),
            "not secrets",
        ),
    ] {
        let p = write(name, 0o600, &body);
        let e = TenantRoots::from_file(&p, &[]).unwrap_err();
        assert!(e.contains(needle) && !e.contains(ROOT_A), "{name}: {e}");
    }
    let rs = write(
        "reserved",
        0o600,
        &format!("platform sha256:{}\n", dig(ROOT_A)),
    );
    assert!(TenantRoots::from_file(&rs, &["platform".to_string()])
        .unwrap_err()
        .contains("reserved"));
    assert!(TenantRoots::from_file(&d.join("missing"), &[])
        .unwrap_err()
        .contains("cannot open"));
}

// ── the wire on top of roots ───────────────────────────────────────────────────────────────────────

#[test]
fn the_tenant_in_storage_and_responses_is_the_id_never_the_token() {
    let d = TempDir::new("tid-wire");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let r = roots();
    let mut g = gates(policy());
    let created = handle(
        &mut s,
        &r,
        &req(
            "POST",
            "/v1/keys.createKey",
            Some(ROOT_A),
            r#"{"ownerId":"o","meta":{"scopes":["events.read"]}}"#,
        ),
        0,
    );
    assert_eq!(created.status, 200, "{}", created.body);
    let key = text(&j(&created), "key").unwrap();
    // resolve reports the id
    let res = handle_with(
        &mut s,
        &r,
        &mut g,
        &req(
            "POST",
            "/v1/keys.resolve",
            Some(SVC),
            &format!(r#"{{"key":"{key}"}}"#),
        ),
        0,
    );
    assert_eq!(
        text(&j(&res), "tenant").as_deref(),
        Some("acme"),
        "{}",
        res.body
    );
    // no response carries the root token
    let list = handle(
        &mut s,
        &r,
        &req("POST", "/v1/keys.listKeys", Some(ROOT_A), "{}"),
        0,
    );
    let verify = handle(
        &mut s,
        &r,
        &req(
            "POST",
            "/v1/keys.verifyKey",
            Some(ROOT_A),
            &format!(r#"{{"key":"{key}"}}"#),
        ),
        0,
    );
    for body in [&created.body, &res.body, &list.body, &verify.body] {
        assert!(!body.contains(ROOT_A), "{body}");
    }
    // and no stored tenant coordinate is the token (or anything that hashes to it)
    let tokens = [ROOT_A, ROOT_B];
    assert!(s
        .scan_tenant_coordinates(&|c| tokens.contains(&c))
        .is_empty());
    assert!(r.is_root_coordinate(ROOT_A) && !r.is_root_coordinate("acme"));
    assert_eq!(s.key_tenant(&key).as_deref(), Some("acme"));
    // the id is not a credential: it authenticates nothing
    for route in [
        "/v1/keys.createKey",
        "/v1/keys.listKeys",
        "/v1/keys.verifyKey",
        "/v1/keys.deleteKey",
    ] {
        assert_eq!(
            handle(&mut s, &r, &req("POST", route, Some("acme"), "{}"), 0).status,
            401,
            "{route}"
        );
    }
    assert_eq!(
        handle(
            &mut s,
            &r,
            &req("GET", "/v1/sys/kleis-status", Some("acme"), ""),
            0
        )
        .status,
        401
    );
    assert_eq!(
        handle(
            &mut s,
            &r,
            &req("GET", "/v1/sys/kleis-status", Some(ROOT_A), ""),
            0
        )
        .status,
        200
    );
}

#[test]
fn roots_are_tenant_scoped_and_an_empty_set_authenticates_nothing() {
    let d = TempDir::new("tid-scope");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let r = roots();
    let ka = text(
        &j(&handle(
            &mut s,
            &r,
            &req(
                "POST",
                "/v1/keys.createKey",
                Some(ROOT_A),
                r#"{"ownerId":"o"}"#,
            ),
            0,
        )),
        "key",
    )
    .unwrap();
    // globex's root sees acme's key as unknown
    let v = handle(
        &mut s,
        &r,
        &req(
            "POST",
            "/v1/keys.verifyKey",
            Some(ROOT_B),
            &format!(r#"{{"key":"{ka}"}}"#),
        ),
        0,
    );
    assert_eq!(v.body, r#"{"valid":false}"#);
    // secrets: written under acme, invisible to globex
    handle(
        &mut s,
        &r,
        &req("POST", "/v1/sys/unseal", None, r#"{"key":"seed"}"#),
        0,
    );
    assert_eq!(
        handle(
            &mut s,
            &r,
            &vault(
                "POST",
                "/v1/secret/data/db",
                ROOT_A,
                r#"{"data":{"pw":"x"}}"#
            ),
            0
        )
        .status,
        200
    );
    assert_eq!(
        handle(
            &mut s,
            &r,
            &vault("GET", "/v1/secret/data/db", ROOT_A, ""),
            0
        )
        .status,
        200
    );
    assert_eq!(
        handle(
            &mut s,
            &r,
            &vault("GET", "/v1/secret/data/db", ROOT_B, ""),
            0
        )
        .status,
        404
    );
    assert!(s.get_secret("acme", "db", 0).is_some());
    assert!(
        s.get_secret(ROOT_A, "db", 0).is_none(),
        "the token is not a coordinate"
    );
    // no roots: every root-authenticated route is a 401, whoever asks
    let none = TenantRoots::new();
    for (m, p) in [
        ("POST", "/v1/keys.createKey"),
        ("POST", "/v1/keys.listKeys"),
        ("POST", "/v1/keys.verifyKey"),
        ("POST", "/v1/keys.deleteKey"),
    ] {
        for b in [Some(ROOT_A), Some(""), None] {
            assert_eq!(
                handle(&mut s, &none, &req(m, p, b, "{}"), 0).status,
                401,
                "{p} {b:?}"
            );
        }
    }
    assert_eq!(
        handle(
            &mut s,
            &none,
            &vault("GET", "/v1/secret/data/db", ROOT_A, ""),
            0
        )
        .status,
        401
    );
    assert_eq!(
        handle(
            &mut s,
            &none,
            &vault("LIST", "/v1/secret/metadata/", ROOT_A, ""),
            0
        )
        .status,
        401
    );
}

#[test]
fn a_later_unseal_cannot_replace_the_seal() {
    let d = TempDir::new("tid-unseal");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let r = roots();
    handle(
        &mut s,
        &r,
        &req("POST", "/v1/sys/unseal", None, r#"{"key":"right-seed"}"#),
        0,
    );
    assert_eq!(
        handle(
            &mut s,
            &r,
            &vault("POST", "/v1/secret/data/a", ROOT_A, r#"{"data":{"v":"1"}}"#),
            0
        )
        .status,
        200
    );
    // a stranger re-unseals with another seed: ignored, the store keeps reading and writing consistently
    let again = handle(
        &mut s,
        &r,
        &req("PUT", "/v1/sys/unseal", None, r#"{"key":"WRONG-seed"}"#),
        0,
    );
    assert_eq!(again.status, 200);
    assert_eq!(
        handle(
            &mut s,
            &r,
            &vault("GET", "/v1/secret/data/a", ROOT_A, ""),
            0
        )
        .status,
        200
    );
    drop(s);
    let mut s2 = CredentialStore::open(d.path()).unwrap();
    s2.unseal(b"right-seed");
    assert!(
        s2.get_secret("acme", "a", 0).is_some(),
        "the sealed value is still under the right seed"
    );
}

// ── keys.issue ─────────────────────────────────────────────────────────────────────────────────────

fn issue(
    s: &mut CredentialStore,
    g: &mut ServiceGates,
    bearer: Option<&str>,
    body: &str,
    now: u64,
) -> Response {
    handle_with(
        s,
        &roots(),
        g,
        &req("POST", "/v1/keys.issue", bearer, body),
        now,
    )
}

fn body(tenant: &str, scopes: &str, issuer_scopes: &str) -> String {
    format!(
        r#"{{"tenant":"{tenant}","ownerId":"{tenant}","name":"ci","scopes":{scopes},"issuer":{{"sub":"logto:u1","scopes":{issuer_scopes}}}}}"#
    )
}

#[test]
fn issuance_is_off_by_default_and_has_its_own_token() {
    let d = TempDir::new("iss-auth");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let b = body("acme", r#"["events.read"]"#, r#"["events.read"]"#);
    let unknown = handle_with(
        &mut s,
        &roots(),
        &mut ServiceGates::disabled(),
        &req("POST", "/v1/nothing", None, ""),
        0,
    );
    for route in ["keys.issue", "keys.list", "keys.revoke"] {
        for bearer in [Some(ADM), Some(ROOT_A), None] {
            let r = handle_with(
                &mut s,
                &roots(),
                &mut ServiceGates::disabled(),
                &req("POST", &format!("/v1/{route}"), bearer, &b),
                0,
            );
            assert_eq!(
                (r.status, &r.body),
                (404, &unknown.body),
                "{route} {bearer:?}"
            );
        }
    }
    let mut g = gates(policy());
    for route in ["keys.issue", "keys.list", "keys.revoke"] {
        for bearer in [
            None,
            Some(""),
            Some(SVC),
            Some(ROOT_A),
            Some("acme"),
            Some(&ADM[..ADM.len() - 1]),
        ] {
            let r = handle_with(
                &mut s,
                &roots(),
                &mut g,
                &req("POST", &format!("/v1/{route}"), bearer, &b),
                0,
            );
            assert_eq!(r.status, 401, "{route} {bearer:?}: {}", r.body);
        }
    }
    assert!(
        s.list_keys("acme", None).is_empty(),
        "nothing was created by a refused call"
    );
    // the issue token opens nothing else: not resolve, not the root routes
    let key = text(&j(&issue(&mut s, &mut g, Some(ADM), &b, 0)), "key").unwrap();
    for (route, bearer) in [
        ("/v1/keys.resolve", ADM),
        ("/v1/keys.createKey", ADM),
        ("/v1/keys.listKeys", ADM),
    ] {
        let r = handle_with(
            &mut s,
            &roots(),
            &mut g,
            &req(
                "POST",
                route,
                Some(bearer),
                &format!(r#"{{"key":"{key}"}}"#),
            ),
            0,
        );
        assert_eq!(r.status, 401, "{route}");
    }
    // and GET is not the route
    assert_eq!(
        handle_with(
            &mut s,
            &roots(),
            &mut g,
            &req("GET", "/v1/keys.issue", Some(ADM), ""),
            0
        )
        .status,
        404
    );
}

#[test]
fn an_issued_key_verifies_and_resolves_to_its_tenant_id() {
    let d = TempDir::new("iss-ok");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut g = gates(policy());
    let r = issue(
        &mut s,
        &mut g,
        Some(ADM),
        r#"{"tenant":"acme","ownerId":"acme","ownerSub":"logto:u9","name":"ci","ttl":3600,
            "scopes":["events.write","events.read","events.read"],
            "issuer":{"sub":"logto:u1","scopes":["events.read","events.write","events.delete"]},
            "ratelimit":{"tokens":5,"refillInterval":60}}"#,
        1000,
    );
    assert_eq!(r.status, 200, "{}", r.body);
    let v = j(&r);
    let key = text(&v, "key").unwrap();
    assert_eq!(text(&v, "tenant").as_deref(), Some("acme"));
    assert_eq!(v.get("expires"), Some(&Json::Num(4_600_000.0)));
    assert!(!r.body.contains(ROOT_A));
    let res = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req(
            "POST",
            "/v1/keys.resolve",
            Some(SVC),
            &format!(r#"{{"key":"{key}","scopes":["events.read","events.write"]}}"#),
        ),
        1001,
    );
    let rv = j(&res);
    assert_eq!(
        (
            res.status,
            text(&rv, "tenant").as_deref(),
            text(&rv, "ownerSub").as_deref()
        ),
        (200, Some("acme"), Some("logto:u9"))
    );
    let meta = s.verify(&key, 1001).unwrap();
    assert_eq!(
        (meta.tenant.as_str(), meta.scopes.clone()),
        (
            "acme",
            vec!["events.read".to_string(), "events.write".to_string()]
        )
    );
    assert_eq!(meta.rate_limit.map(|r| r.tokens), Some(5));
    // ownerSub defaults to the issuer
    let r2 = issue(
        &mut s,
        &mut g,
        Some(ADM),
        &body("acme", r#"["events.read"]"#, r#"["events.read"]"#),
        1000,
    );
    let m2 = s.verify(&text(&j(&r2), "key").unwrap(), 1001).unwrap();
    assert_eq!(m2.owner_sub, "logto:u1");
    // list shows both, revoke is tenant-scoped
    let list = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req("POST", "/v1/keys.list", Some(ADM), r#"{"tenant":"acme"}"#),
        1001,
    );
    let Some(Json::Arr(keys)) = j(&list).get("keys").cloned() else {
        panic!("{}", list.body)
    };
    assert_eq!(keys.len(), 2);
    assert!(!list.body.contains(&key), "list never returns key material");
    let id = text(&v, "keyId").unwrap();
    let foreign = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req(
            "POST",
            "/v1/keys.revoke",
            Some(ADM),
            &format!(r#"{{"tenant":"globex","keyId":"{id}"}}"#),
        ),
        1001,
    );
    assert_eq!(foreign.status, 404);
    assert!(
        s.verify(&key, 1002).is_some(),
        "another tenant's revoke changed nothing"
    );
    let ok = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req(
            "POST",
            "/v1/keys.revoke",
            Some(ADM),
            &format!(r#"{{"tenant":"acme","keyId":"{id}"}}"#),
        ),
        1002,
    );
    assert_eq!(ok.status, 200);
    let res = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req(
            "POST",
            "/v1/keys.resolve",
            Some(SVC),
            &format!(r#"{{"key":"{key}"}}"#),
        ),
        1003,
    );
    assert_eq!(text(&j(&res), "code").as_deref(), Some("REVOKED"));
    let other = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req("POST", "/v1/keys.list", Some(ADM), r#"{"tenant":"globex"}"#),
        1003,
    );
    assert_eq!(j(&other).get("keys"), Some(&Json::Arr(vec![])));
}

#[test]
fn a_key_never_carries_a_scope_its_issuer_does_not_hold() {
    let d = TempDir::new("iss-priv");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut g = gates(policy());
    let cases: &[(&str, &str, &[&str])] = &[
        (
            r#"["events.write"]"#,
            r#"["events.read"]"#,
            &["events.write"],
        ),
        (
            r#"["events.read","events.write"]"#,
            r#"["events.read"]"#,
            &["events.write"],
        ),
        (
            r#"["events.read","events.delete","events.write"]"#,
            r#"["events.read"]"#,
            &["events.delete", "events.write"],
        ),
        (r#"["events.read"]"#, r#"[]"#, &["events.read"]),
        (
            r#"["events.*"]"#,
            r#"["events.read","events.write"]"#,
            &["events.*"],
        ), // no wildcards
        (r#"["Events.read"]"#, r#"["events.read"]"#, &["Events.read"]), // exact, case-sensitive
        (
            r#"["events.read "]"#,
            r#"["events.read"]"#,
            &["events.read "],
        ), // no trimming
    ];
    for (scopes, held, offending) in cases {
        let r = issue(&mut s, &mut g, Some(ADM), &body("acme", scopes, held), 0);
        assert_eq!(r.status, 403, "{scopes} vs {held}: {}", r.body);
        let v = j(&r);
        assert_eq!(text(&v, "code").as_deref(), Some("SCOPE_NOT_HELD"));
        let Some(Json::Arr(got)) = v.get("scopes").cloned() else {
            panic!("{}", r.body)
        };
        let mut got: Vec<String> = got
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_string)
            .collect();
        got.sort();
        let mut want: Vec<String> = offending.iter().map(|s| s.to_string()).collect();
        want.sort();
        assert_eq!(got, want, "{scopes} vs {held}");
    }
    assert!(
        s.list_keys("acme", None).is_empty(),
        "a refused issuance creates nothing"
    );
    // the issuer holding MORE than requested, or exactly what is requested, is fine
    for (scopes, held) in [
        (r#"["a"]"#, r#"["a","b"]"#),
        (r#"["a","b"]"#, r#"["b","a"]"#),
        (r#"[]"#, r#"[]"#),
    ] {
        assert_eq!(
            issue(&mut s, &mut g, Some(ADM), &body("acme", scopes, held), 0).status,
            200,
            "{scopes} {held}"
        );
    }
    // nothing is dropped silently: a non-string scope, or a non-string issuer scope, is a 400
    for b in [
        body("acme", r#"["a",1]"#, r#"["a"]"#),
        body("acme", r#"["a",null]"#, r#"["a"]"#),
        body("acme", r#"["a"]"#, r#"["a",{"x":1}]"#),
        body("acme", r#""a""#, r#"["a"]"#),
        body("acme", r#"["a"]"#, r#""a""#),
        body("acme", r#"[""]"#, r#"[""]"#),
        body("acme", r#"["a,b"]"#, r#"["a,b"]"#),
    ] {
        let r = issue(&mut s, &mut g, Some(ADM), &b, 0);
        assert_eq!(r.status, 400, "{b}: {}", r.body);
    }
    // an issuer is mandatory
    let no_issuer = r#"{"tenant":"acme","name":"ci","scopes":["a"]}"#;
    assert_eq!(issue(&mut s, &mut g, Some(ADM), no_issuer, 0).status, 400);
    let no_sub = r#"{"tenant":"acme","name":"ci","scopes":["a"],"issuer":{"scopes":["a"]}}"#;
    assert_eq!(issue(&mut s, &mut g, Some(ADM), no_sub, 0).status, 400);
    assert_eq!(s.list_keys("acme", None).len(), 3);
}

#[test]
fn denied_scopes_are_refused_even_when_the_issuer_holds_them() {
    let d = TempDir::new("iss-deny");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut g = gates(policy());
    let b = body(
        "acme",
        r#"["events.read","events.residency.ack"]"#,
        r#"["events.read","events.residency.ack"]"#,
    );
    let r = issue(&mut s, &mut g, Some(ADM), &b, 0);
    assert_eq!(r.status, 403);
    assert_eq!(text(&j(&r), "code").as_deref(), Some("SCOPE_NOT_GRANTABLE"));
    assert!(s.list_keys("acme", None).is_empty());
    let ok = body(
        "acme",
        r#"["events.read"]"#,
        r#"["events.read","events.residency.ack"]"#,
    );
    assert_eq!(issue(&mut s, &mut g, Some(ADM), &ok, 0).status, 200);
}

#[test]
fn issuance_validates_the_explicit_tenant_and_bounds_every_input() {
    let d = TempDir::new("iss-bounds");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut g = gates(policy());
    let base = |extra: &str| {
        format!(
            r#"{{"tenant":"acme","name":"ci","scopes":["a"],"issuer":{{"sub":"u","scopes":["a"]}}{extra}}}"#
        )
    };
    // the tenant: required, a valid id, not reserved, taken from the body only
    for t in [
        r#""""#,
        r#""platform""#,
        r#""a:b""#,
        r#""acme|x""#,
        r#"null"#,
        r#"12"#,
        r#""Bearer x""#,
        r#""ACME ""#,
    ] {
        let b = format!(
            r#"{{"tenant":{t},"name":"ci","scopes":["a"],"issuer":{{"sub":"u","scopes":["a"]}}}}"#
        );
        let r = issue(&mut s, &mut g, Some(ADM), &b, 0);
        assert_eq!(r.status, 400, "{t}: {}", r.body);
    }
    let missing = r#"{"name":"ci","scopes":["a"],"issuer":{"sub":"u","scopes":["a"]}}"#;
    assert_eq!(issue(&mut s, &mut g, Some(ADM), missing, 0).status, 400);
    // names, owners, ttl, rate limits, sizes
    let long_name = "n".repeat(65);
    let many: Vec<String> = (0..17).map(|i| format!("\"s{i}\"")).collect();
    let big_issuer: Vec<String> = (0..65).map(|i| format!("\"s{i}\"")).collect();
    for (what, b) in [
        (
            "empty name",
            base("").replace(r#""name":"ci""#, r#""name":"""#),
        ),
        ("no name", base("").replace(r#""name":"ci","#, "")),
        (
            "long name",
            base("").replace(r#""name":"ci""#, &format!(r#""name":"{long_name}""#)),
        ),
        (
            "name with |",
            base("").replace(r#""name":"ci""#, r#""name":"a|b""#),
        ),
        ("ttl 0", base(r#","ttl":0"#)),
        ("ttl huge", base(r#","ttl":315360001"#)),
        ("ttl string", base(r#","ttl":"60""#)),
        ("rate 0", base(r#","ratelimit":{"tokens":0}"#)),
        ("rate huge", base(r#","ratelimit":{"tokens":1000001}"#)),
        (
            "17 scopes",
            base("").replace(
                r#""scopes":["a"],"#,
                &format!(r#""scopes":[{}],"#, many.join(",")),
            ),
        ),
        (
            "65 issuer scopes",
            base("").replace(
                r#""scopes":["a"]}"#,
                &format!(r#""scopes":[{}]}}"#, big_issuer.join(",")),
            ),
        ),
        (
            "long scope",
            base("").replace(
                r#""scopes":["a"],"#,
                &format!(r#""scopes":["{}"],"#, "s".repeat(129)),
            ),
        ),
        ("owner with |", base(r#","ownerId":"a|b""#)),
        ("not an object", "[1,2]".to_string()),
        ("not json", "nope".to_string()),
    ] {
        let r = issue(&mut s, &mut g, Some(ADM), &b, 0);
        assert!(r.status == 400, "{what}: {} {}", r.status, r.body);
    }
    let huge = format!("{}{}", base(""), " ".repeat(9000));
    assert_eq!(issue(&mut s, &mut g, Some(ADM), &huge, 0).status, 413);
    assert!(
        s.list_keys("acme", None).is_empty(),
        "no refused request created a key"
    );
    assert_eq!(
        issue(&mut s, &mut g, Some(ADM), &base(r#","ttl":315360000"#), 0).status,
        200
    );
}

#[test]
fn a_tenant_cannot_hold_unbounded_keys_and_the_gate_is_throttled() {
    let d = TempDir::new("iss-limits");
    let mut s = CredentialStore::open(d.path()).unwrap();
    let mut g = gates(IssuePolicy {
        max_keys_per_tenant: 2,
        max_per_minute: 4,
        ..policy()
    });
    let b = body("acme", r#"["a"]"#, r#"["a"]"#);
    let first = issue(&mut s, &mut g, Some(ADM), &b, 600);
    assert_eq!(first.status, 200);
    assert_eq!(issue(&mut s, &mut g, Some(ADM), &b, 600).status, 200);
    let r = issue(&mut s, &mut g, Some(ADM), &b, 600);
    assert_eq!(
        (r.status, text(&j(&r), "code").as_deref()),
        (409, Some("TENANT_KEY_LIMIT"))
    );
    // another tenant is unaffected; revoking frees a slot
    assert_eq!(
        issue(
            &mut s,
            &mut g,
            Some(ADM),
            &body("globex", r#"["a"]"#, r#"["a"]"#),
            600
        )
        .status,
        200
    );
    // the 4th admitted call (the 409 above counted) is the last in this window
    let r = issue(&mut s, &mut g, Some(ADM), &b, 600);
    assert_eq!(
        (r.status, text(&j(&r), "code").as_deref()),
        (429, Some("ISSUE_THROTTLED")),
        "{}",
        r.body
    );
    // a new window admits again; revoking frees the tenant slot
    let id = text(&j(&first), "keyId").unwrap();
    let rv = handle_with(
        &mut s,
        &roots(),
        &mut g,
        &req(
            "POST",
            "/v1/keys.revoke",
            Some(ADM),
            &format!(r#"{{"tenant":"acme","keyId":"{id}"}}"#),
        ),
        660,
    );
    assert_eq!(rv.status, 200);
    assert_eq!(issue(&mut s, &mut g, Some(ADM), &b, 660).status, 200);
    // wrong tokens are not throttled and do not consume the budget
    let mut g2 = gates(IssuePolicy {
        max_per_minute: 1,
        ..policy()
    });
    for _ in 0..10 {
        assert_eq!(issue(&mut s, &mut g2, Some("nope"), &b, 0).status, 401);
    }
    assert_eq!(issue(&mut s, &mut g2, Some(ADM), &b, 0).status, 200);
}

// ── legacy stores: tenant == root token ────────────────────────────────────────────────────────────

const LEGACY: &str = "legacy-root-token-0123456789abcdef0123456789abcdef";
const SEED: &[u8] = b"unseal-seed-for-the-test";

/// A store as the pre-roots wire wrote it: the root token IS the tenant.
fn legacy_store(d: &TempDir) -> (String, String) {
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(SEED);
    s.create_account(LEGACY, "alice", "pw", "a@x", "Alice")
        .unwrap();
    let k = s
        .create_with_meta(
            LEGACY,
            "acme",
            "ci",
            None,
            0,
            kleis::CreateKeyMeta {
                owner_sub: "alice".into(),
                scopes: vec!["events.read".into()],
                ..Default::default()
            },
        )
        .unwrap();
    let revoked = s.create(LEGACY, "acme", "old", None, 0).unwrap();
    s.revoke(LEGACY, &revoked.id).unwrap(); // journals `tenant=<token>` in the audit chain
    s.rel_write(LEGACY, "deployment:d1", "write", "user:alice")
        .unwrap();
    s.put_secret(LEGACY, "db/pw", b"{\"pw\":\"hunter2\"}", None, 0)
        .unwrap();
    s.put_secret(LEGACY, "leased", b"x", Some(100), 0).unwrap();
    s.grant_read(LEGACY, "db/pw", "user:alice").unwrap();
    let sess = s.open_session(LEGACY, "alice", 1000, 0).unwrap();
    s.oidc_put_access("at1", LEGACY, "alice", 1000).unwrap();
    s.oidc_put_code(
        "code1",
        &kleis::OidcCode {
            tenant: LEGACY.into(),
            user: "alice".into(),
            client: "c".into(),
            redirect: "r".into(),
            nonce: "n".into(),
            challenge: "".into(),
        },
        1000,
    )
    .unwrap();
    // an unrelated tenant that must be left alone
    s.create_with_meta("other", "o", "k", None, 0, Default::default())
        .unwrap();
    s.put_secret("other", "keep", b"1", None, 0).unwrap();
    (k.key, sess)
}

fn legacy_roots() -> TenantRoots {
    // the operator mapped the old token to some tenant id (this is the dangerous configuration)
    let mut r = TenantRoots::new();
    r.add_token("acme", LEGACY).unwrap();
    r
}

#[test]
fn a_store_written_with_the_root_as_tenant_is_refused_loudly() {
    let d = TempDir::new("leg-refuse");
    legacy_store(&d);
    let s = CredentialStore::open(d.path()).unwrap();
    let e = refuse_legacy_store(&s, &legacy_roots()).unwrap_err();
    assert!(
        !e.contains(LEGACY),
        "the refusal never prints the token: {e}"
    );
    for c in [
        "keys=",
        "rel=",
        "secrets=",
        "leases=",
        "accounts=",
        "sessions=",
        "audit=",
        "kleis migrate-tenant",
        "ROTATE",
    ] {
        assert!(e.contains(c), "{c}: {e}");
    }
    // roots that do not include the legacy token do not trip it (nothing to detect)
    assert!(refuse_legacy_store(&s, &roots()).is_ok());
    // an empty store is fine for any roots
    let d2 = TempDir::new("leg-empty");
    let s2 = CredentialStore::open(d2.path()).unwrap();
    assert!(refuse_legacy_store(&s2, &legacy_roots()).is_ok());
    // and the scan sees only what matches
    let hits = s.scan_tenant_coordinates(&|c| c == LEGACY);
    let names: Vec<&str> = hits.iter().map(|(n, _)| *n).collect();
    for n in [
        "keys", "rel", "secrets", "leases", "accounts", "sessions", "audit",
    ] {
        assert!(names.contains(&n), "{n} in {names:?}");
    }
    assert!(s
        .scan_tenant_coordinates(&|c| c == "other")
        .iter()
        .any(|(n, _)| *n == "keys"));
}

#[test]
fn migration_moves_everything_to_the_tenant_id_and_nothing_else() {
    let d = TempDir::new("leg-migrate");
    let (key, sess) = legacy_store(&d);
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(SEED);
    let admin = AdminAction::new("ops:alice", "legacy tenant migration");
    let before = s.tenant_inventory(LEGACY);
    assert!(
        before.keys >= 4
            && before.rel >= 1
            && before.secrets == 2
            && before.leases == 1
            && before.accounts >= 4
            && before.sessions == 3,
        "{before:?}"
    );
    let other_before = s.tenant_inventory("other");

    let moved = s.migrate_tenant(&admin, LEGACY, "acme").unwrap();
    assert_eq!(moved, before);
    assert_eq!(
        s.tenant_inventory(LEGACY).total(),
        0,
        "nothing is left under the old coordinate"
    );
    assert_eq!(s.tenant_inventory("acme"), before, "everything arrived");
    assert_eq!(
        s.tenant_inventory("other"),
        other_before,
        "an unrelated tenant is untouched"
    );
    assert!(s.pending_tenant_migrations().is_empty());

    // behaviour under the new coordinate
    let meta = s.verify(&key, 1).unwrap();
    assert_eq!(
        (meta.tenant.as_str(), meta.scopes.clone()),
        ("acme", vec!["events.read".to_string()])
    );
    assert!(s.rel_check("acme", "deployment:d1", "write", "user:alice"));
    assert!(!s.rel_check(LEGACY, "deployment:d1", "write", "user:alice"));
    assert_eq!(
        s.get_secret("acme", "db/pw", 1).as_deref(),
        Some(&b"{\"pw\":\"hunter2\"}"[..])
    );
    assert!(s.get_secret(LEGACY, "db/pw", 1).is_none());
    assert!(
        s.get_secret("acme", "leased", 50).is_some()
            && s.get_secret("acme", "leased", 100).is_none(),
        "the lease moved with it"
    );
    assert!(s.can_read("acme", "db/pw", "user:alice"));
    assert!(s.authenticate("acme", "alice", "pw").is_some());
    assert_eq!(
        s.verify_session(&sess, 1),
        Some(("acme".to_string(), "alice".to_string()))
    );
    assert_eq!(
        s.oidc_get_access("at1", 1),
        Some(("acme".to_string(), "alice".to_string()))
    );
    assert_eq!(
        s.oidc_take_code("code1", 1).map(|c| c.tenant),
        Some("acme".to_string())
    );
    assert_eq!(s.get_secret("other", "keep", 0).as_deref(), Some(&b"1"[..]));

    // the audit chain gained started/completed events that carry a digest, never the token
    let log = s.audit_log();
    let mig: Vec<_> = log
        .iter()
        .filter(|e| e.kind.starts_with("tenant_migration"))
        .collect();
    assert_eq!(mig.len(), 2);
    for e in &mig {
        assert!(
            !e.detail.contains(LEGACY)
                && e.detail.contains("to=acme")
                && e.detail.contains("ops:alice"),
            "{e:?}"
        );
    }
    // the OLD events (revocation) still name the token: this is why rotation is mandatory
    assert!(log.iter().any(|e| e.detail.contains(LEGACY)));

    // idempotent: a second run has nothing to move
    assert_eq!(
        s.migrate_tenant(&admin, LEGACY, "acme").unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput,
        "target now has data"
    );
    drop(s);

    // the migrated store still carries the old token in its audit chain: serving it with the OLD token
    // configured as a root is refused; with a rotated token it starts.
    let s = CredentialStore::open(d.path()).unwrap();
    let e = refuse_legacy_store(&s, &legacy_roots()).unwrap_err();
    assert!(e.contains("audit=") && !e.contains("keys="), "{e}");
    let mut rotated = TenantRoots::new();
    rotated.add_token("acme", ROOT_A).unwrap();
    assert!(refuse_legacy_store(&s, &rotated).is_ok());
}

#[test]
fn migration_refuses_what_it_cannot_do_safely_and_changes_nothing() {
    let d = TempDir::new("leg-refuse-mig");
    legacy_store(&d);
    let admin = AdminAction::new("ops", "r");
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(SEED);
    let total = s.tenant_inventory(LEGACY).total();
    let kind = |r: std::io::Result<kleis::tenant::TenantInventory>| r.unwrap_err().kind();
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    // bad targets
    for to in [
        "",
        "a:b",
        "x y",
        &"a".repeat(65),
        LEGACY.replace('-', ":").as_str(),
    ] {
        assert_eq!(
            kind(s.migrate_tenant(&admin, LEGACY, to)),
            InvalidInput,
            "{to:?}"
        );
    }
    // same id, empty source, ':' in the source
    assert_eq!(kind(s.migrate_tenant(&admin, "acme", "acme")), InvalidInput);
    assert_eq!(kind(s.migrate_tenant(&admin, "", "acme")), InvalidInput);
    assert_eq!(kind(s.migrate_tenant(&admin, "a:b", "acme")), InvalidInput);
    // no named admin
    assert_eq!(
        kind(s.migrate_tenant(&AdminAction::new("", "r"), LEGACY, "acme")),
        InvalidInput
    );
    assert_eq!(
        kind(s.migrate_tenant(&AdminAction::new("a", " "), LEGACY, "acme")),
        InvalidInput
    );
    // never merges into a tenant that already has data
    assert_eq!(
        kind(s.migrate_tenant(&admin, LEGACY, "other")),
        InvalidInput
    );
    assert_eq!(
        s.tenant_inventory(LEGACY).total(),
        total,
        "refusals changed nothing"
    );
    assert!(s.pending_tenant_migrations().is_empty());
    drop(s);
    // a sealed store cannot re-seal the secrets
    let mut sealed = CredentialStore::open(d.path()).unwrap();
    assert_eq!(
        kind(sealed.migrate_tenant(&admin, LEGACY, "acme")),
        Unsupported
    );
    assert_eq!(sealed.tenant_inventory(LEGACY).total(), total);
}

#[test]
fn a_prefix_move_is_refused_while_another_tenant_contains_a_colon() {
    // `{legacy}:` is a prefix of `{legacy}:x:...`: with a tenant such as "<legacy>:x" present, moving by
    // prefix would capture its records. The migration refuses instead of guessing.
    let d = TempDir::new("leg-colon");
    legacy_store(&d);
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(SEED);
    s.create_with_meta(
        &format!("{LEGACY}:x"),
        "o",
        "k",
        None,
        0,
        Default::default(),
    )
    .unwrap();
    let before = s.tenant_inventory(LEGACY).total();
    let e = s
        .migrate_tenant(&AdminAction::new("ops", "r"), LEGACY, "acme")
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("ambiguous"), "{e}");
    assert_eq!(s.tenant_inventory(LEGACY).total(), before);
    assert!(
        s.pending_tenant_migrations().is_empty(),
        "refused before anything was written"
    );
}

#[test]
fn a_migration_that_stops_half_way_blocks_serving_until_it_is_finished() {
    let d = TempDir::new("leg-halfway");
    legacy_store(&d);
    let admin = AdminAction::new("ops", "r");
    // a WRONG seed: the first secret does not open, so the migration aborts after the key/rel moves
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(b"the-wrong-seed");
    let e = s.migrate_tenant(&admin, LEGACY, "acme").unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
    assert!(!e.to_string().contains(LEGACY));
    assert_eq!(s.pending_tenant_migrations().len(), 1);
    drop(s);
    let s = CredentialStore::open(d.path()).unwrap();
    // refused even with a rotated, unrelated set of roots: the store itself is half-moved
    let e = refuse_legacy_store(&s, &roots()).unwrap_err();
    assert!(e.contains("half-way") && !e.contains(LEGACY), "{e}");
    drop(s);
    // finishing it with the right seed completes and clears the marker; a different target is refused
    let mut s = CredentialStore::open(d.path()).unwrap();
    s.unseal(SEED);
    assert_eq!(
        s.migrate_tenant(&admin, LEGACY, "elsewhere")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    s.migrate_tenant(&admin, LEGACY, "acme").unwrap();
    assert!(s.pending_tenant_migrations().is_empty());
    assert_eq!(s.tenant_inventory(LEGACY).total(), 0);
    assert!(s.get_secret("acme", "db/pw", 1).is_some());
    drop(s);
    let s = CredentialStore::open(d.path()).unwrap();
    assert!(refuse_legacy_store(&s, &roots()).is_ok());
}

// ── the binary ─────────────────────────────────────────────────────────────────────────────────────

mod binary {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    fn file(d: &TempDir, name: &str, body: &str) -> std::path::PathBuf {
        let p = d.join(name);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    fn kleis(args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_kleis"));
        c.args(args).env("KLEIS_NO_ANCHOR", "1");
        c
    }

    /// Run a command that is expected to exit on its own; one that is still running after 20 s (a server
    /// that started when it should have refused) is killed and fails the test instead of hanging it.
    fn run(mut c: Command) -> (bool, String) {
        let mut child = c
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let t0 = std::time::Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if t0.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the command was still running after 20s: a server started where it should have refused");
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        let mut err = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        (status.success(), err)
    }

    struct Server(Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn call(port: u16, path: &str, bearer: &str, body: &str) -> (u16, String) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let head = format!("POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        sock.write_all(head.as_bytes()).unwrap();
        let mut out = String::new();
        sock.read_to_string(&mut out).unwrap();
        let status = out.split_whitespace().nth(1).unwrap().parse().unwrap();
        (
            status,
            out.split_once("\r\n\r\n")
                .map(|(_, b)| b.to_string())
                .unwrap_or_default(),
        )
    }

    #[test]
    fn the_old_command_line_with_a_root_token_is_refused_with_an_explanation() {
        let d = TempDir::new("bin-old");
        let (ok, err) = run(kleis(&["serve", "0", d.path().to_str().unwrap(), LEGACY]));
        assert!(!ok);
        assert!(
            err.contains("KLEIS_ROOTS_FILE") && err.contains("no longer") && !err.contains(LEGACY),
            "{err}"
        );
    }

    #[test]
    fn serving_a_legacy_store_is_refused_then_migrate_tenant_and_a_rotated_root_fix_it() {
        let d = TempDir::new("bin-mig");
        std::fs::create_dir_all(d.join("data")).unwrap();
        let data = d.join("data");
        {
            let dd = TempDir(data.clone());
            legacy_store(&dd);
            std::mem::forget(dd); // keep the directory; TempDir::drop would delete it
        }
        let dir = data.to_str().unwrap();
        let dig = |t: &str| kleis::sha256::sha256_hex(t.as_bytes());
        let legacy_roots = file(
            &d,
            "roots-legacy",
            &format!("acme sha256:{}\n", dig(LEGACY)),
        );
        let (ok, err) = run({
            let mut c = kleis(&["serve", "0", dir]);
            c.env("KLEIS_ROOTS_FILE", &legacy_roots);
            c
        });
        assert!(
            !ok && err.contains("Refusing to serve")
                && err.contains("migrate-tenant")
                && !err.contains(LEGACY),
            "{err}"
        );

        // dry run changes nothing and says what would move
        let tokfile = file(&d, "legacy-token", &format!("{LEGACY}\n"));
        let (ok, err) = run(kleis(&[
            "migrate-tenant",
            dir,
            tokfile.to_str().unwrap(),
            "acme",
        ]));
        assert!(
            ok && err.contains("dry run") && err.contains("secrets=2"),
            "{err}"
        );
        // --apply needs a named actor
        let (ok, err) = run(kleis(&[
            "migrate-tenant",
            dir,
            tokfile.to_str().unwrap(),
            "acme",
            "--apply",
        ]));
        assert!(!ok && err.contains("KLEIS_ADMIN_ACTOR"), "{err}");
        // and the seed, because the legacy tenant owns secrets
        let (ok, err) = run({
            let mut c = kleis(&[
                "migrate-tenant",
                dir,
                tokfile.to_str().unwrap(),
                "acme",
                "--apply",
            ]);
            c.env("KLEIS_ADMIN_ACTOR", "ops:test");
            c
        });
        assert!(!ok && err.contains("unseal"), "{err}");
        let seed = file(&d, "seed", std::str::from_utf8(SEED).unwrap());
        let (ok, err) = run({
            let mut c = kleis(&[
                "migrate-tenant",
                dir,
                tokfile.to_str().unwrap(),
                "acme",
                "--apply",
            ]);
            c.env("KLEIS_ADMIN_ACTOR", "ops:test")
                .env("KLEIS_UNSEAL_SEED_FILE", &seed);
            c
        });
        assert!(
            ok && err.contains("ROTATE") && !err.contains(LEGACY),
            "{err}"
        );

        // still refused with the old root (the audit chain keeps the token) ...
        let (ok, err) = run({
            let mut c = kleis(&["serve", "0", dir]);
            c.env("KLEIS_ROOTS_FILE", &legacy_roots);
            c
        });
        assert!(!ok && err.contains("audit="), "{err}");
        // ... and serves with a rotated one
        let rotated = file(
            &d,
            "roots-rotated",
            &format!("acme sha256:{}\n", dig(ROOT_A)),
        );
        let port = free_port();
        let mut child = kleis(&["serve", &port.to_string(), dir])
            .env("KLEIS_ROOTS_FILE", &rotated)
            .stderr(Stdio::piped())
            .spawn()
            .map(Server)
            .unwrap();
        let mut lines = BufReader::new(child.0.stderr.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(lines.read_line(&mut line).unwrap() > 0, "server died");
            if line.contains("credential wire") {
                break;
            }
        }
        assert!(line.contains("1 tenant root(s)"), "{line}");
        let (st, body) = call(port, "/v1/keys.listKeys", ROOT_A, "{}");
        assert_eq!(st, 200, "{body}");
        assert!(
            body.contains("\"ci\"") && !body.contains(LEGACY) && !body.contains(ROOT_A),
            "{body}"
        );
        assert_eq!(
            call(port, "/v1/keys.listKeys", LEGACY, "{}").0,
            401,
            "the retired token authenticates nothing"
        );
        assert_eq!(
            call(port, "/v1/keys.listKeys", "acme", "{}").0,
            401,
            "the tenant id is not a credential"
        );
    }

    #[test]
    fn serving_requires_distinct_credentials_and_valid_files() {
        let d = TempDir::new("bin-cfg");
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let dir = data.to_str().unwrap();
        let dig = |t: &str| kleis::sha256::sha256_hex(t.as_bytes());
        let roots_ok = file(&d, "roots", &format!("acme sha256:{}\n", dig(ROOT_A)));
        let svc = file(&d, "svc", SVC);
        let adm = file(&d, "adm", ADM);
        let same = file(&d, "same", ROOT_A);
        type Case<'a> = (&'a str, Vec<(&'a str, std::path::PathBuf)>, &'a str);
        let cases: Vec<Case<'_>> = vec![
            (
                "issue token == root",
                vec![
                    ("KLEIS_ROOTS_FILE", roots_ok.clone()),
                    ("KLEIS_ISSUE_TOKEN_FILE", same.clone()),
                ],
                "must differ from every tenant root",
            ),
            (
                "resolve token == root",
                vec![
                    ("KLEIS_ROOTS_FILE", roots_ok.clone()),
                    ("KLEIS_SERVICE_TOKEN_FILE", same.clone()),
                ],
                "must differ from every tenant root",
            ),
            (
                "resolve == issue",
                vec![
                    ("KLEIS_SERVICE_TOKEN_FILE", svc.clone()),
                    ("KLEIS_ISSUE_TOKEN_FILE", svc.clone()),
                ],
                "must differ",
            ),
            (
                "missing roots",
                vec![("KLEIS_ROOTS_FILE", d.join("nope"))],
                "cannot open",
            ),
            (
                "missing issue token",
                vec![("KLEIS_ISSUE_TOKEN_FILE", d.join("nope"))],
                "cannot open",
            ),
        ];
        for (name, env, needle) in cases {
            let mut c = kleis(&["serve", "0", dir]);
            for (k, v) in &env {
                c.env(k, v);
            }
            let (ok, err) = run(c);
            assert!(
                !ok && err.contains(needle)
                    && !err.contains(ROOT_A)
                    && !err.contains(SVC)
                    && !err.contains(ADM),
                "{name}: {err}"
            );
        }
        let _ = adm;
    }
}
