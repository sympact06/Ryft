//! Every release ships THIRD_PARTY_LICENSES.txt, so it must name every crate in
//! Cargo.lock. script/third-party-licenses.sh writes it.

use std::{collections::BTreeSet, fs, path::Path};

#[test]
fn third_party_licenses_name_every_locked_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let lock = fs::read_to_string(root.join("Cargo.lock")).unwrap();
    let notices = fs::read_to_string(root.join("THIRD_PARTY_LICENSES.txt")).unwrap();
    let listed: BTreeSet<&str> = notices
        .lines()
        .filter_map(|line| line.strip_prefix("- "))
        .map(str::trim_end)
        .collect();
    let missing: Vec<String> = lock
        .split("[[package]]")
        .skip(1)
        .filter_map(|package| {
            let field = |key: &str| {
                package.lines().find_map(|line| {
                    line.trim_end()
                        .strip_prefix(key)?
                        .strip_prefix(" = \"")?
                        .strip_suffix('"')
                })
            };
            // Ryft's own crates have no source and are under LICENSE.
            field("source")?;
            Some(format!("{} {}", field("name")?, field("version")?))
        })
        .filter(|package| !listed.contains(package.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "Run script/third-party-licenses.sh: THIRD_PARTY_LICENSES.txt doesn't name {missing:?}"
    );
}
