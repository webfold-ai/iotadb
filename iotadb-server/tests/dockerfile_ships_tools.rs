//! The image ships every tool an operator needs next to `iotadb-server`: today the offline blob garbage collector.
//!
//! This is a SOURCE-level row (no Docker needed, so it runs in every `cargo test`): every shipped tool must be a `[[bin]]` of this
//! package, be copied out of the build stage, be copied by the `prebuilt` stage, and be copied into the runtime image. The image
//! itself was smoke-tested separately on the build box (see the PR text); this row is what stops the Dockerfile and the package from
//! drifting apart again. Each missing-line case is applied to the text and must be reported (a case that changes nothing fails).

use std::path::Path;

/// The binaries the image ships.
const SHIPPED: [&str; 2] = ["iotadb-server", "iotadb-blob-gc"];

/// What is wrong with `dockerfile` / `cargo_toml` for the shipped tools, one line per problem.
fn problems(dockerfile: &str, cargo_toml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bins: Vec<&str> = cargo_toml
        .split("[[bin]]")
        .skip(1)
        .filter_map(|block| {
            block
                .lines()
                .find_map(|l| l.trim().strip_prefix("name = \"")?.strip_suffix('"'))
        })
        .collect();
    for tool in SHIPPED {
        if !bins.contains(&tool) {
            out.push(format!(
                "{tool} is not a [[bin]] of iotadb-server (bins: {bins:?})"
            ));
        }
        let has = |needle: String| {
            dockerfile.lines().any(|l| {
                l.trim_start().starts_with(&needle)
                    || (needle.starts_with("cp ") && l.contains(&needle))
            })
        };
        if !dockerfile
            .lines()
            .any(|l| l.contains(&format!("cp target/release/{tool} /out/{tool}")))
        {
            out.push(format!(
                "the build stage does not copy target/release/{tool} to /out/{tool}"
            ));
        }
        if !has(format!("COPY .prebuilt/{tool} /out/{tool}")) {
            out.push(format!("the prebuilt stage does not COPY .prebuilt/{tool}"));
        }
        if !has(format!("COPY --from=bin /out/{tool} /usr/local/bin/{tool}")) {
            out.push(format!(
                "the runtime stage does not COPY {tool} into /usr/local/bin"
            ));
        }
    }
    out
}

fn read(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(name))
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn the_image_ships_the_server_and_the_blob_collector() {
    let (dockerfile, cargo) = (read("Dockerfile"), read("Cargo.toml"));
    assert_eq!(problems(&dockerfile, &cargo), Vec::<String>::new());
}

#[test]
fn each_missing_line_is_reported() {
    let (dockerfile, cargo) = (read("Dockerfile"), read("Cargo.toml"));
    for tool in SHIPPED {
        for needle in [
            format!("cp target/release/{tool} /out/{tool}"),
            format!("COPY .prebuilt/{tool} /out/{tool}"),
            format!("COPY --from=bin /out/{tool} /usr/local/bin/{tool}"),
        ] {
            // drop the needle (and, for the build stage, only that cp), keeping the rest of the line when it carries other commands
            let mutated: String = dockerfile
                .lines()
                .map(|l| {
                    if l.contains(&needle) && l.trim_start().starts_with("COPY") {
                        String::new()
                    } else {
                        l.replace(&format!(" && {needle}"), "").replace(&needle, "")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_ne!(
                mutated, dockerfile,
                "{needle}: the case changed nothing, so it proves nothing"
            );
            let found = problems(&mutated, &cargo);
            assert!(!found.is_empty(), "{needle}: removing it was not reported");
            assert!(
                found.iter().any(|p| p.contains(tool)),
                "{needle}: the report does not name {tool}: {found:?}"
            );
        }
        let without_bin = cargo.replace(&format!("name = \"{tool}\""), "name = \"renamed\"");
        assert!(
            problems(&dockerfile, &without_bin)
                .iter()
                .any(|p| p.contains("not a [[bin]]")),
            "{tool}: a renamed [[bin]] was not reported"
        );
    }
}
