//! Durable packed crew benchmark. Verification traverses every live output
//! outside the timing interval. The incremental path never reads the oracle.
use anyhow::Result;
use crew_stream::{Edits, Lease};
use iotadb::{
    open, seal_to_dir,
    tree::{packed, Tree},
    Lorelake,
};
use std::{collections::BTreeMap, path::Path, time::Instant};
use time::OffsetDateTime;
use wirefold::content::dasl;
fn main() -> Result<()> {
    let restart = match std::env::args().nth(1).as_deref() {
        Some("restart") => true,
        Some("first") => false,
        _ => anyhow::bail!("first or restart"),
    };
    let n = std::env::var("CREW_SIZE")
        .unwrap_or_else(|_| "100000".into())
        .parse::<usize>()?;
    assert!((100..=1_000_000).contains(&n));
    let mut oracle: BTreeMap<String, String> = (0..n)
        .map(|i| (i.to_string(), format!("a{i}|g{}", i / 10)))
        .collect();
    let path = Path::new("lake");
    let scope = "crew";
    let recipe = b"crew.identity.v1";
    let approved = ["https://local.invalid/changes".parse()?];
    let locations = br#"{"locations":[{"addrs":[{"url":"https://local.invalid/changes"}]}]}"#;
    let legacy = std::env::var_os("CREW_LEGACY").is_some();
    let density = std::env::var("CREW_DENSITY")
        .unwrap_or_else(|_| "512".into())
        .parse::<usize>()?;
    let first = Instant::now();
    let mut lake = if restart {
        open(64, 256, 1024, path).unwrap()
    } else {
        std::fs::create_dir(path)?;
        let mut db = Lorelake::new(64, 256, 1024);
        db.commit_tree("packs/crew", &Tree::empty(), vec![]);
        db
    };
    let mut head = lake.resolve_ref("packs/crew").unwrap();
    for (i, (label, want)) in [
        ("initial", n),
        ("repeat", 0),
        ("single", 1),
        ("group", 10),
        ("retract", 1),
        ("unsubscribe", 0),
        ("restart", 0),
    ]
    .into_iter()
    .enumerate()
    {
        let t = if i == 0 || restart {
            first
        } else {
            Instant::now()
        };
        let edits: Edits = match i {
            2 => vec![("7".into(), Some("b7|g0".into()))],
            3 => (40..50)
                .map(|x| (x.to_string(), Some(format!("a{x}|g4b"))))
                .collect(),
            4 => vec![("7".into(), Some("retracted|g0".into()))],
            5 => vec![("45".into(), None)],
            _ => vec![],
        };
        if restart == (i == 6) {
            let report = if i == 0 && !legacy {
                packed::seed(
                    &mut lake,
                    scope,
                    &head,
                    dasl(recipe).hash().try_into().unwrap(),
                    &oracle,
                    density,
                    |v| dasl(v.as_bytes()).hash().try_into().unwrap(),
                    String::as_bytes,
                )
                .unwrap()
            } else if i == 0 || std::env::var_os("CREW_SCAN").is_some() {
                let mut changes: BTreeMap<_, _> = oracle
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            Some(dasl(v.as_bytes()).hash().try_into().unwrap()),
                        )
                    })
                    .collect();
                let mut values = BTreeMap::new();
                for (k, v) in &edits {
                    changes.insert(
                        k.clone(),
                        v.as_ref()
                            .map(|v| dasl(v.as_bytes()).hash().try_into().unwrap()),
                    );
                    if let Some(v) = v {
                        values.insert(k, v);
                    }
                }
                packed::project(
                    &mut lake,
                    scope,
                    &head,
                    dasl(recipe).hash().try_into().unwrap(),
                    &changes,
                    |k| {
                        Ok::<_, ()>(
                            values
                                .get(&k.to_owned())
                                .copied()
                                .unwrap_or_else(|| &oracle[k])
                                .as_bytes()
                                .to_vec(),
                        )
                    },
                )
                .unwrap()
            } else {
                let lease = Lease {
                    scope,
                    head: &head,
                    recipe,
                    revision: i as u64,
                };
                let (root, bytes) = lease.seal(&edits)?;
                lease.apply(
                    &mut lake,
                    root,
                    locations,
                    &approved,
                    OffsetDateTime::now_utc,
                    |url, max| {
                        assert_eq!(url, &approved[0]);
                        assert!(bytes.len() <= max);
                        Ok(Some(bytes.clone()))
                    },
                    |_, v| Ok(v.as_bytes().to_vec()),
                )?
            };
            assert_eq!(report.produced.len(), want);
            assert_eq!(report.retired.len(), usize::from(i == 5));
            let compute = t.elapsed();
            let sealing = Instant::now();
            let (chunks, bytes) = if head != report.version {
                let r = if legacy
                    || (i != 0 && std::env::var_os("CREW_RETAIN_WARM").is_none())
                    || std::env::var_os("CREW_REAL_FS").is_some()
                {
                    seal_to_dir(&lake, path)?
                } else {
                    crew_stream::seal::publish(&lake, path)?
                };
                anyhow::ensure!(
                    r.refs_behind == 0 && r.refs_diverged.is_empty(),
                    "ref conflict"
                );
                (r.chunks_written, r.bytes_written)
            } else {
                (0, 0)
            };
            let seal = sealing.elapsed();
            head = report.version;
            println!(
                "{label} {want} {:.3} {:.3} {:.3} {chunks} {bytes} {head}",
                t.elapsed().as_secs_f64() * 1000.,
                compute.as_secs_f64() * 1000.,
                seal.as_secs_f64() * 1000.
            );
        }
        for (k, v) in edits {
            match v {
                Some(s) => {
                    oracle.insert(k, s);
                }
                None => {
                    oracle.remove(&k);
                }
            }
        }
        if restart == (i == 6) {
            let mut seen = 0;
            packed::visit(&lake, scope, &head, |k, v| {
                assert_eq!(oracle[k].as_bytes(), v);
                seen += 1;
            })
            .unwrap();
            assert_eq!(seen, oracle.len());
        }
    }
    Ok(())
}
