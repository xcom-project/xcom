//! Golden vectors: the exact bytes of every frame variant. A failure here is
//! a wire change. Regenerate only on purpose, with `examples/gen_vectors.rs`.

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

mod wire {
    pub use xcom_proto::file::*;
    pub use xcom_proto::*;
}

#[path = "support/cases.rs"]
mod cases;
#[path = "support/negative.rs"]
mod negative;

type TestResult = Result<(), Box<dyn Error>>;

fn vector_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors")
}

fn load(variant: cases::Variant) -> Result<Value, Box<dyn Error>> {
    let text = fs::read_to_string(vector_dir().join(variant.path()))?;
    Ok(serde_json::from_str(&text)?)
}

fn cases_of(doc: &Value) -> Result<&Vec<Value>, String> {
    doc["cases"]
        .as_array()
        .ok_or_else(|| "no cases array".into())
}

fn hex_of(case: &Value) -> Result<&str, String> {
    case["hex"].as_str().ok_or_else(|| "no hex string".into())
}

/// Every `.json` under the vector directory, as `frame/X.json` or `file/X.json`.
fn files_on_disk() -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut out = BTreeSet::new();
    for sub in ["frame", "file"] {
        for entry in fs::read_dir(vector_dir().join(sub))? {
            out.insert(format!("{sub}/{}", entry?.file_name().to_string_lossy()));
        }
    }
    Ok(out)
}

#[test]
fn every_vector_encodes_to_its_bytes() -> TestResult {
    let vectors = cases::vectors();
    let expected: BTreeSet<String> = vectors.keys().map(|v| v.path()).collect();
    assert_eq!(files_on_disk()?, expected);
    for (variant, frames) in &vectors {
        let doc = load(*variant)?;
        let pinned: Vec<&str> = cases_of(&doc)?
            .iter()
            .map(hex_of)
            .collect::<Result<_, _>>()?;
        let encoded: Vec<String> = frames
            .iter()
            .map(|f| cases::to_hex(&xcom_proto::encode(f)))
            .collect();
        assert_eq!(encoded, pinned, "{}", variant.path());
    }
    Ok(())
}

#[test]
fn every_vector_decodes_to_its_fields() -> TestResult {
    for (variant, frames) in cases::vectors() {
        let doc = load(variant)?;
        assert_eq!(doc["frame"], variant.frame, "{}", variant.path());
        assert_eq!(doc["file"].as_str(), variant.file, "{}", variant.path());
        let pinned = cases_of(&doc)?;
        assert_eq!(pinned.len(), frames.len(), "{}", variant.path());
        for (case, frame) in pinned.iter().zip(&frames) {
            let bytes = cases::from_hex(hex_of(case)?)?;
            let mut rest = bytes.as_slice();
            let decoded = xcom_proto::read_frame(&mut rest)?.ok_or("vector holds no frame")?;
            assert!(rest.is_empty(), "{}: trailing bytes", variant.path());
            assert_eq!(&decoded, frame, "{}", variant.path());
            assert_eq!(cases::describe(&decoded), (variant, case["fields"].clone()));
        }
    }
    Ok(())
}

/// Every `.json` under `negative/` and `generated/`, as `dir/X.json`.
fn judged_files_on_disk() -> Result<BTreeSet<String>, Box<dyn Error>> {
    let mut out = BTreeSet::new();
    for sub in ["negative", "generated"] {
        for entry in fs::read_dir(vector_dir().join(sub))? {
            out.insert(format!("{sub}/{}", entry?.file_name().to_string_lossy()));
        }
    }
    Ok(out)
}

#[test]
fn every_judged_vector_is_on_disk_as_generated() -> TestResult {
    let all = negative::all();
    let expected: BTreeSet<String> = all.iter().map(|c| c.path()).collect();
    assert_eq!(judged_files_on_disk()?, expected);
    for case in &all {
        let text = fs::read_to_string(vector_dir().join(case.path()))?;
        let on_disk: Value = serde_json::from_str(&text)?;
        assert_eq!(on_disk, case.document(), "{}", case.path());
    }
    Ok(())
}

#[test]
fn every_judged_vector_gets_its_outcome() {
    for case in negative::all() {
        let input = case.input();
        let mut stream = input.as_slice();
        let result = xcom_proto::read_frame(&mut stream);
        match case.expect {
            negative::Expect::Reject(reason) => {
                let err = result.expect_err(case.name);
                let (kind, text) = negative::rust_error_for(reason);
                assert_eq!(err.kind(), kind, "{}: {err}", case.name);
                assert!(err.to_string().starts_with(text), "{}: {err}", case.name);
            }
            negative::Expect::Accept { frame, .. } => {
                assert_eq!(result.unwrap(), Some(frame), "{}", case.name);
                assert!(stream.is_empty(), "{}: trailing bytes", case.name);
            }
        }
    }
}
