// SPDX-License-Identifier: GPL-3.0-or-later
//! Runs every `testvectors/*.json` file through the real crates (docs/protocol/10 §10.2).

use std::collections::BTreeSet;

use nibble_testkit::vectors::{documented_areas, load_all, runners};

#[test]
fn every_vector_file_has_a_runner_and_every_vector_passes() {
    let files = load_all();
    let table = runners();
    let runner_areas: BTreeSet<&str> = table.iter().map(|(a, _)| *a).collect();
    let file_areas: BTreeSet<&str> = files.iter().map(|f| f.area.as_str()).collect();
    let documented = documented_areas();
    let documented: BTreeSet<&str> = documented.iter().map(String::as_str).collect();

    // A file without a runner, or without a row in the 10.3 table, is an error.
    let unrun: Vec<_> = file_areas.difference(&runner_areas).collect();
    assert!(unrun.is_empty(), "vector files without a runner: {unrun:?}");
    let undocumented: Vec<_> = file_areas.difference(&documented).collect();
    assert!(
        undocumented.is_empty(),
        "files not in the 10.3 table: {undocumented:?}"
    );
    // An area of 10.3 that has a file must have a runner (implied above), and a runner must
    // have a file: no stale runner.
    let stale: Vec<_> = runner_areas.difference(&file_areas).collect();
    assert!(stale.is_empty(), "runners without a vector file: {stale:?}");
    // `sensitivity` (05 §5.8) is the only documented area without vectors (it maps platform
    // signals); every other documented area must have a file.
    let missing: Vec<_> = documented
        .difference(&file_areas)
        .filter(|a| **a != "sensitivity")
        .collect();
    assert!(
        missing.is_empty(),
        "documented areas without a file: {missing:?}"
    );

    let mut total = 0;
    for (area, run) in table {
        let file = files.iter().find(|f| f.area == area).expect("file");
        run(file);
        total += file.vectors.len();
    }
    assert!(total >= 100, "only {total} vectors ran");
}

#[test]
fn file_format_checks_reject_bad_files() {
    use nibble_testkit::vectors::parse;
    let good = r#"{"format":1,"area":"x","spec":"docs/protocol/10-test-vectors.md","vectors":[
        {"name":"a","input":{},"output":{}}]}"#;
    assert_eq!(parse("x", good).vectors.len(), 1);
    let bad = [
        good.replace("\"format\":1", "\"format\":2"),
        good.replace("\"area\":\"x\"", "\"area\":\"y\""),
        good.replace("\"output\":{}", "\"output\":{},\"error\":\"e\""),
        good.replace("\"output\":{}", "\"junk\":1"),
        good.replace("\"name\":\"a\"", "\"name\":\"A_b\""),
        good.replace("{\"name\":\"a\",\"input\":{},\"output\":{}}", "{\"name\":\"a\",\"input\":{},\"output\":{}},{\"name\":\"a\",\"input\":{},\"error\":\"e\"}"),
        good.replace("10-test-vectors.md", "nope.md"),
    ];
    for (i, text) in bad.iter().enumerate() {
        let r = std::panic::catch_unwind(|| parse("x", text));
        assert!(r.is_err(), "bad file {i} was accepted");
    }
}
