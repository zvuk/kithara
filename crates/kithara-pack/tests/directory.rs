use kithara_pack::{Decoder, Limits, PackPin, Writer};
use kithara_test_utils::kithara;
use sha2::{Digest, Sha256};

#[kithara::test]
fn verified_directory_addresses_only_exact_payload_ranges() {
    let limits = Limits {
        entries: 4,
        entry_bytes: 4096,
        payload_bytes: 8192,
    };
    let mut writer = Writer::new(Vec::new(), limits);
    writer.append("one", 3, &b"abc"[..]).expect("first file");
    writer.append("empty", 0, &b""[..]).expect("empty file");
    writer
        .append("dir/two", 700, &vec![9; 700][..])
        .expect("last file");
    let bytes = writer.finish().expect("complete archive");
    let pin = PackPin {
        byte_length: bytes.len() as u64,
        sha256: Sha256::digest(&bytes).into(),
    };
    let mut reader = Decoder::new(pin, limits).expect("bounded pin");
    let mut input = &bytes[..];
    while !input.is_empty() {
        reader.next(&mut input).expect("valid archive");
    }
    let directory = reader.finish().expect("verified directory");
    assert_eq!(directory.pin(), pin);
    assert_eq!(directory.range("one"), Some(512..515));
    assert_eq!(directory.range("empty"), Some(1536..1536));
    let range = directory.range("dir/two").expect("third entry");
    let start = usize::try_from(range.start).expect("bounded fixture offset");
    let end = usize::try_from(range.end).expect("bounded fixture offset");
    assert_eq!(&bytes[start..end], &[9; 700]);
    assert_eq!(directory.range("missing"), None);
    assert_eq!(directory.entries().count(), 3);
}

#[kithara::test]
fn rejects_a_pin_larger_than_the_resource_budget_before_consuming_bytes() {
    let limits = Limits {
        entries: 1,
        entry_bytes: 10,
        payload_bytes: 10,
    };
    let pin = PackPin {
        byte_length: 1 << 30,
        sha256: [0; 32],
    };
    assert!(Decoder::new(pin, limits).is_err());
}
