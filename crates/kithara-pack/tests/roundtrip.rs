use kithara_pack::{Decoder, Event, Limits, PackPin, Writer};
use kithara_test_utils::kithara;
use sha2::{Digest, Sha256};

fn limits() -> Limits {
    Limits {
        entries: 8,
        entry_bytes: 4096,
        payload_bytes: 8192,
    }
}

fn pin(bytes: &[u8]) -> PackPin {
    PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(bytes).into(),
    }
}

fn pack() -> Vec<u8> {
    let mut writer = Writer::new(Vec::new(), limits());
    writer
        .append("manifest.json", 2, &b"{}"[..])
        .expect("valid test fixture");
    writer
        .append("assets/empty", 0, &b""[..])
        .expect("valid test fixture");
    writer
        .append("assets/data.bin", 1031, &vec![7; 1031][..])
        .expect("valid test fixture");
    writer.finish().expect("valid test fixture")
}

#[kithara::test]
fn deterministic_standard_tar_and_arbitrary_chunk_boundaries() {
    let bytes = pack();
    assert_eq!(bytes, pack());
    let mut archive = tar::Archive::new(&bytes[..]);
    assert_eq!(archive.entries().expect("valid test fixture").count(), 3);
    for size in [1, 7, 511, 512, 513, 65536] {
        let mut reader = Decoder::new(pin(&bytes), limits()).expect("bounded fixture");
        let mut names = Vec::new();
        let mut payloads = Vec::<Vec<u8>>::new();
        for chunk in bytes.chunks(size) {
            let mut input = chunk;
            while !input.is_empty() {
                match reader.next(&mut input).expect("valid test fixture") {
                    Some(Event::Entry(entry)) => {
                        names.push(entry.path);
                        payloads.push(Vec::new());
                    }
                    Some(Event::Data { offset, bytes }) => {
                        let output = payloads.last_mut().expect("valid test fixture");
                        assert_eq!(offset, output.len() as u64);
                        output.extend_from_slice(bytes);
                    }
                    None => {}
                }
            }
        }
        reader.finish().expect("valid test fixture");
        assert_eq!(names, ["manifest.json", "assets/empty", "assets/data.bin"]);
        assert_eq!(payloads, [b"{}".to_vec(), vec![], vec![7; 1031]]);
    }
}

fn decode(bytes: &[u8], caps: Limits) -> Result<(), kithara_pack::Error> {
    let mut reader = Decoder::new(pin(bytes), caps)?;
    let mut input = bytes;
    while !input.is_empty() {
        reader.next(&mut input)?;
    }
    reader.finish().map(|_| ())
}

fn edit_header(bytes: &mut [u8], edit: impl FnOnce(&mut tar::Header)) {
    let mut header = tar::Header::new_ustar();
    header.as_mut_bytes().copy_from_slice(&bytes[..512]);
    edit(&mut header);
    header.set_cksum();
    bytes[..512].copy_from_slice(header.as_bytes());
}

#[kithara::test]
fn rejects_unsafe_paths_links_extensions_checksums_and_padding() {
    for path in [
        "../escape",
        "/absolute",
        "a//b",
        "a/./b",
        "a/../b",
        "C:/drive",
        "a\\b",
        "line\nbreak",
    ] {
        let mut bytes = pack();
        edit_header(&mut bytes, |header| {
            header.as_mut_bytes()[..100].fill(0);
            header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        });
        assert!(decode(&bytes, limits()).is_err(), "{path}");
        let mut writer = Writer::new(Vec::new(), limits());
        assert!(writer.append(path, 0, &b""[..]).is_err());
        assert!(writer.finish().is_err());
    }
    for kind in [
        tar::EntryType::Symlink,
        tar::EntryType::Link,
        tar::EntryType::Directory,
        tar::EntryType::XHeader,
        tar::EntryType::GNULongName,
        tar::EntryType::GNUSparse,
    ] {
        let mut bytes = pack();
        edit_header(&mut bytes, |header| header.set_entry_type(kind));
        assert!(decode(&bytes, limits()).is_err());
    }
    let mut bytes = pack();
    bytes[10] ^= 1;
    assert!(decode(&bytes, limits()).is_err());
    let mut reader = Decoder::new(pin(&bytes), limits()).expect("bounded fixture");
    assert!(reader.next(&mut &bytes[..]).is_err());
    assert!(matches!(
        reader.next(&mut &[][..]),
        Err(kithara_pack::Error::Failed)
    ));
    assert!(reader.finish().is_err());
    let mut bytes = pack();
    bytes[514] = 1;
    assert!(decode(&bytes, limits()).is_err());
}

#[kithara::test]
fn rejects_duplicates_limits_short_long_and_failed_writes() {
    let bytes = pack();
    for caps in [
        Limits {
            entries: 2,
            ..limits()
        },
        Limits {
            entry_bytes: 1000,
            ..limits()
        },
        Limits {
            payload_bytes: 1032,
            ..limits()
        },
    ] {
        assert!(matches!(
            decode(&bytes, caps),
            Err(kithara_pack::Error::Limit)
        ));
    }
    let mut duplicate = bytes.clone();
    // Both names have the same encoded length; keep the second header structurally valid.
    edit_header(&mut duplicate[1024..], |header| {
        header
            .set_path("manifest.json")
            .expect("valid test fixture");
    });
    assert!(decode(&duplicate, limits()).is_err());
    let mut writer = Writer::new(Vec::new(), limits());
    writer
        .append("one", 0, &b""[..])
        .expect("valid test fixture");
    assert!(writer.append("one", 0, &b""[..]).is_err());
    assert!(writer.append("two", 0, &b""[..]).is_err());
    assert!(writer.finish().is_err());
    for (size, data) in [(2, &b"x"[..]), (1, &b"xx"[..])] {
        let mut writer = Writer::new(Vec::new(), limits());
        assert!(writer.append("data", size, data).is_err());
        assert!(writer.finish().is_err());
    }
}

#[kithara::test]
fn refuses_truncation_trailing_bytes_changed_payload_and_wrong_pin() {
    let bytes = pack();
    for end in [
        0,
        1,
        511,
        512,
        513,
        1024,
        bytes.len() - 1,
        bytes.len() - 512,
    ] {
        assert!(decode(&bytes[..end], limits()).is_err(), "truncation {end}");
    }
    for tail in [vec![0], vec![0; 512], vec![1; 512], pack()] {
        let mut extended = bytes.clone();
        extended.extend(tail);
        assert!(decode(&extended, limits()).is_err());
    }
    let mut corrupt = bytes.clone();
    corrupt[512] ^= 1;
    let mut reader = Decoder::new(pin(&bytes), limits()).expect("bounded fixture");
    let mut input = &corrupt[..];
    while !input.is_empty() {
        reader.next(&mut input).expect("valid test fixture");
    }
    assert!(matches!(
        reader.finish(),
        Err(kithara_pack::Error::Integrity)
    ));
    let wrong = PackPin {
        byte_length: bytes.len() as u64 + 512,
        ..pin(&bytes)
    };
    let mut reader = Decoder::new(wrong, limits()).expect("bounded wrong pin");
    let mut input = &bytes[..];
    while !input.is_empty() {
        reader.next(&mut input).expect("valid framing");
    }
    assert!(reader.finish().is_err());
}

#[kithara::test]
fn large_payload_slices_borrow_the_input_instead_of_copying() {
    let mut reader = Decoder::new(
        PackPin {
            byte_length: 1_001_984,
            sha256: [0; 32],
        },
        Limits {
            entries: 1,
            entry_bytes: 1_000_000,
            payload_bytes: 1_000_000,
        },
    )
    .expect("bounded fixture");
    let mut header = tar::Header::new_ustar();
    header.set_path("large").expect("valid test fixture");
    header.set_size(1_000_000);
    header.set_cksum();
    let mut input = &header.as_bytes()[..];
    assert!(matches!(
        reader.next(&mut input).expect("valid test fixture"),
        Some(Event::Entry(_))
    ));
    let chunk = [7; 65536];
    let mut input = &chunk[..];
    match reader
        .next(&mut input)
        .expect("valid test fixture")
        .expect("valid test fixture")
    {
        Event::Data { bytes, offset } => {
            assert_eq!(offset, 0);
            assert_eq!(bytes.as_ptr(), chunk.as_ptr());
        }
        Event::Entry(_) => panic!("expected data"),
    }
}
