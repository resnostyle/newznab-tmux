//! Replay of the PHP parse fixtures from `xbmc4lyfe/newznab-tmux`
//! (`rust/crates/ingest/tests/fixtures/parse/golden.jsonl`, GPL-3).
//!
//! Subjects, file counters, binary hashes, xref tokens, message ids, dates and
//! article bounds are checked against this crate. Collection names stay on
//! `tests/parity.rs`, which uses this repo's own regex export. Per-article
//! obfuscation rows are not replayed: this repo's PHP pipeline has no such marker.

use std::path::PathBuf;

use nntmux_binaries::dates::{header_time, parse_article_date};
use nntmux_binaries::file_counter;
use nntmux_binaries::header::{self, PartError};
use nntmux_binaries::xref;
use nntmux_core::hashing::{binary_identity_hash, to_hex};
use nntmux_core::utf8;
use serde_json::Value;

fn golden(kind: &str) -> Vec<Value> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ingest-parse/golden.jsonl");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("golden row"))
        .filter(|row| row["kind"] == kind)
        .collect()
}

fn decode(hex_text: &str) -> Vec<u8> {
    (0..hex_text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex_text[index..index + 2], 16).expect("hex"))
        .collect()
}

fn hex_of(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| hex_encode(value.as_bytes()))
        .collect()
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        out.push_str(&format!("{byte:02x}"));
        out
    })
}

#[test]
fn subjects_and_file_counters_match_the_php_fixtures() {
    let rows = golden("subject");
    assert!(rows.len() > 500, "{} subjects", rows.len());
    let mut failures = Vec::new();
    for row in &rows {
        let subject = decode(row["subject"].as_str().unwrap());
        let found = header::parse_subject(&subject);
        let label = String::from_utf8_lossy(&subject);
        match row["raw_base"].as_str() {
            None => {
                if found.is_some() {
                    failures.push(format!("parsed a subject PHP left whole: {label:?}"));
                }
            }
            Some(raw) => {
                let Some(found) = found else {
                    failures.push(format!("missed a multipart subject: {label:?}"));
                    continue;
                };
                let part = row["part"].as_u64().unwrap();
                let total = row["total"].as_u64().unwrap();
                if found.part_number != part || found.total_parts != total {
                    failures.push(format!(
                        "part {label:?}: rust {}/{} php {part}/{total}",
                        found.part_number, found.total_parts
                    ));
                }
                let mut name = decode(raw);
                if !contains_yenc(&subject) {
                    name.extend_from_slice(b" yEnc");
                }
                if found.name != name {
                    failures.push(format!(
                        "base {label:?}\n  rust {}\n  php  {}",
                        hex_encode(&found.name),
                        hex_encode(&name)
                    ));
                }
            }
        }
        // Their php-final `HeaderParser::FILE_COUNTER_PATTERN` misses counters this
        // repo's `SubjectFileCounter` keeps: a slash with spaces (`[02/ 50]`) and a
        // counter at the end of the subject (`004/387`). A counter both found must
        // still agree.
        let base = decode(row["base"].as_str().unwrap());
        let actual = file_counter::parse(&base)
            .map(|counter| {
                [
                    i64::from(counter.file_number),
                    i64::from(counter.total_files),
                ]
            })
            .unwrap_or([0, 0]);
        let expected = [
            row["counter"][0].as_i64().unwrap(),
            row["counter"][1].as_i64().unwrap(),
        ];
        if expected != [0, 0] && actual != expected {
            failures.push(format!(
                "counter {label:?}: rust {actual:?} php {expected:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn binary_hashes_match_the_php_fixtures() {
    for row in golden("binary") {
        let base_bytes = decode(row["base"].as_str().unwrap());
        let from_bytes = decode(row["from"].as_str().unwrap());
        let base = utf8::clean(&base_bytes);
        let from = utf8::clean(&from_bytes);
        let file = u32::try_from(row["file"].as_u64().unwrap()).unwrap();
        let hash = to_hex(&binary_identity_hash(file, &base, &from));
        assert_eq!(hash, row["hash"].as_str().unwrap(), "{row}");
    }
}

#[test]
fn xrefs_match_the_php_fixtures() {
    for row in golden("xref") {
        let xref_text = String::from_utf8(decode(row["xref"].as_str().unwrap())).unwrap();
        let expected = |key| {
            row[key]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hex_of(&xref::tokens(&xref_text)),
            expected("tokens"),
            "{row}"
        );
        assert_eq!(
            hex_of(&xref::group_names(&xref_text)),
            expected("groups"),
            "{row}"
        );
    }
}

#[test]
fn message_ids_match_the_php_fixtures() {
    for row in golden("message_id") {
        let id = decode(row["id"].as_str().unwrap());
        let error = header::validate_part(1, &id).err().map(|err| match err {
            PartError::InvalidPartNumber => "Invalid part number",
            PartError::InvalidMessageId => "Invalid message ID",
        });
        assert_eq!(error, row["error"].as_str(), "{row}");
    }
    assert!(header::validate_part(0, b"<a@b>").is_err());
}

#[test]
fn dates_match_the_php_fixtures() {
    for row in golden("date") {
        let date = row["date"].as_str().unwrap();
        let expected = row["time"].as_i64();
        assert_eq!(parse_article_date(date), expected, "{date}");
        assert_eq!(header_time(date), expected, "{date}");
    }
}

#[test]
fn article_bounds_ignore_numbers_outside_the_request() {
    let row = &golden("range")[0];
    let numbers = row["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|header| header["Number"].as_u64().unwrap());
    let bounds = header::article_range(
        numbers,
        Some(row["first"].as_u64().unwrap()),
        Some(row["last"].as_u64().unwrap()),
    );
    assert_eq!(
        bounds,
        Some((
            row["result"]["firstArticleNumber"].as_u64().unwrap(),
            row["result"]["lastArticleNumber"].as_u64().unwrap(),
        ))
    );
}

fn contains_yenc(subject: &[u8]) -> bool {
    subject
        .windows(4)
        .any(|window| window.eq_ignore_ascii_case(b"yenc"))
}
