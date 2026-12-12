//! Behaviours at the edge of the wire format that `docs/spec` states by
//! citing this test: what the reference codec does with input no conforming
//! sender writes. A change here is a change to the spec.

use std::collections::BTreeMap;
use std::io::{self, Cursor};

use xcom_proto::file::FileFrame;
use xcom_proto::{decode, encode, read_frame, Frame, Hello};

fn error_of(bytes: &[u8]) -> io::Error {
    decode(bytes).expect_err("the body must be rejected")
}

fn create(writer: Option<u64>) -> Frame {
    Frame::File(FileFrame::Create {
        req: 1,
        path: b"/a".to_vec(),
        mode: 0o644,
        exclusive: false,
        writer,
    })
}

#[test]
fn writer_some_zero_is_written_as_none_and_read_back_as_none() {
    assert_eq!(encode(&create(Some(0))), encode(&create(None)));
    let body = &encode(&create(Some(0)))[4..];
    assert_eq!(decode(body).unwrap(), create(None));
}

#[test]
fn string_accepts_nul_and_byte_order_mark_and_rejects_non_scalar_encodings() {
    let message = |bytes: &[u8]| {
        let mut body = vec![9u8];
        body.extend_from_slice(&1u64.to_le_bytes());
        body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        body.extend_from_slice(bytes);
        decode(&body)
    };
    assert!(message(b"a\0b").is_ok());
    assert!(message("\u{feff}x".as_bytes()).is_ok());
    assert!(message("\u{10ffff}".as_bytes()).is_ok());
    for bad in [
        &[0xc0, 0xaf][..],
        &[0xed, 0xa0, 0x80],
        &[0xf4, 0x90, 0x80, 0x80],
        &[0xe2, 0x82],
        &[0xff],
    ] {
        let err = message(bad).expect_err("not UTF-8");
        assert_eq!(err.to_string(), "string is not UTF-8", "{bad:x?}");
    }
}

fn hello_body(entries: &[(&str, &str)]) -> Vec<u8> {
    let mut body = vec![1u8];
    body.extend_from_slice(&5u32.to_le_bytes());
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (k, v) in entries {
        for text in [k, v] {
            body.extend_from_slice(&(text.len() as u32).to_le_bytes());
            body.extend_from_slice(text.as_bytes());
        }
    }
    body.extend_from_slice(&1u32.to_le_bytes());
    body
}

fn fingerprints_of(frame: Frame) -> BTreeMap<String, String> {
    match frame {
        Frame::Hello(Hello { fingerprints, .. }) => fingerprints,
        other => panic!("not a Hello: {other:?}"),
    }
}

#[test]
fn map_accepts_unsorted_keys_and_keeps_the_last_of_a_duplicate() {
    let unsorted = fingerprints_of(decode(&hello_body(&[("b", "2"), ("a", "1")])).unwrap());
    assert_eq!(
        unsorted.into_iter().collect::<Vec<_>>(),
        [
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "2".to_string()),
        ]
    );
    let duplicate = fingerprints_of(decode(&hello_body(&[("a", "1"), ("a", "2")])).unwrap());
    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate["a"], "2");
}

#[test]
fn a_file_frame_with_no_file_tag_is_a_truncated_body() {
    assert_eq!(error_of(&[11]).to_string(), "frame body truncated");
}

#[test]
fn an_unknown_file_tag_is_found_after_the_request_id_is_read() {
    let with_req = [&[11u8, 99][..], &1u64.to_le_bytes()].concat();
    assert_eq!(error_of(&with_req).to_string(), "unknown file frame tag 99");
    assert_eq!(error_of(&[11, 99]).to_string(), "frame body truncated");
}

#[test]
fn an_unknown_tag_is_found_only_after_the_whole_body_is_read() {
    let mut stream = vec![];
    stream.extend_from_slice(&1000u32.to_le_bytes());
    stream.push(0xee);
    stream.extend_from_slice(&[0; 3]);
    let err = read_frame(&mut Cursor::new(stream.clone())).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

    stream.extend_from_slice(&[0; 996]);
    let err = read_frame(&mut Cursor::new(stream)).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert_eq!(err.to_string(), "unknown frame tag 238");
}

#[test]
fn a_length_out_of_range_has_this_text() {
    for len in [0u32, (64 << 20) + 1, u32::MAX] {
        let err = read_frame(&mut Cursor::new(len.to_le_bytes())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), format!("frame length {len} out of range"));
    }
}

#[test]
fn a_huge_list_count_in_a_short_body_is_rejected_without_the_memory() {
    // Spawn with 4294967295 argv items and nothing after the count. A decoder
    // that reserved space for the count would ask for more than 100 GB.
    let mut body = vec![2u8];
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(error_of(&body).to_string(), "frame body truncated");
    let hello = [&[1u8][..], &5u32.to_le_bytes(), &u32::MAX.to_le_bytes()].concat();
    assert_eq!(error_of(&hello).to_string(), "frame body truncated");
}

#[test]
fn a_set_attr_with_a_non_canonical_mode_or_time_value_reads_as_the_canonical_one() {
    let canonical = Frame::File(FileFrame::SetAttr {
        req: 1,
        path: b"/a".to_vec(),
        mode: None,
        atime: xcom_proto::file::SetTime::Keep,
        mtime: xcom_proto::file::SetTime::Now,
    });
    let mut bytes = encode(&canonical);
    let n = bytes.len();
    bytes[n - 22..n - 18].copy_from_slice(&0o644u32.to_le_bytes());
    bytes[n - 17..n - 9].copy_from_slice(&5u64.to_le_bytes());
    bytes[n - 8..].copy_from_slice(&6u64.to_le_bytes());
    assert_ne!(bytes, encode(&canonical));
    assert_eq!(decode(&bytes[4..]).unwrap(), canonical);
}
