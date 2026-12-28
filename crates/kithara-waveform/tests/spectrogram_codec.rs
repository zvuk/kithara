#![forbid(unsafe_code)]

use kithara_blob::BlobError;
use kithara_test_utils::kithara;
use kithara_waveform::{MAX_BUCKETS, SPECTROGRAM_BYTES_VERSION, Spectrogram, SpectrogramError};

fn cells(columns: usize) -> Vec<u8> {
    (0..columns * Spectrogram::ROWS)
        .map(|index| u8::try_from(index % 256).expect("index fits in a cell"))
        .collect()
}

fn image(columns: usize) -> Spectrogram {
    Spectrogram::try_from((columns, cells(columns))).expect("whole columns inside the limit")
}

fn wire(rows: u32, columns: u32, body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend(SPECTROGRAM_BYTES_VERSION.to_le_bytes());
    bytes.extend(rows.to_le_bytes());
    bytes.extend(columns.to_le_bytes());
    bytes.extend(body);
    bytes
}

fn written(value: &Spectrogram) -> Vec<u8> {
    let mut bytes = Vec::new();
    value.write_to(&mut bytes);
    bytes
}

#[kithara::test]
fn round_trip_keeps_column_major_cells() {
    assert_eq!(SPECTROGRAM_BYTES_VERSION, 1);
    assert_eq!(Spectrogram::ROWS, 108);
    assert_eq!(Spectrogram::MAX_COLUMNS, MAX_BUCKETS);
    for columns in [0, 1, 2, 3] {
        let value = image(columns);
        assert_eq!(value.columns(), columns);
        assert_eq!(value.cells(), cells(columns));
        let bytes = written(&value);
        let expected = wire(
            u32::try_from(Spectrogram::ROWS).expect("row count fits in u32"),
            u32::try_from(columns).expect("column count fits in u32"),
            value.cells(),
        );
        assert_eq!(bytes, expected);
        let parsed = Spectrogram::try_from(bytes.as_slice()).expect("valid blob round-trips");
        assert_eq!(parsed, value);
        assert_eq!(parsed.columns(), columns);
        assert_eq!(parsed.cells(), value.cells());
    }
}

#[kithara::test]
#[case(0)]
#[case(2)]
#[case(SPECTROGRAM_BYTES_VERSION + 10)]
fn foreign_version_is_a_typed_error(#[case] version: u32) {
    let mut bytes = written(&image(2));
    bytes[..4].copy_from_slice(&version.to_le_bytes());
    assert!(matches!(
        Spectrogram::try_from(bytes.as_slice()),
        Err(BlobError::Version { found, expected })
            if found == version && expected == SPECTROGRAM_BYTES_VERSION
    ));
}

#[kithara::test]
fn truncated_body_is_corrupt() {
    let bytes = written(&image(2));
    assert!(bytes.len() > 12);
    for end in 0..bytes.len() {
        assert!(matches!(
            Spectrogram::try_from(&bytes[..end]),
            Err(BlobError::Corrupt)
        ));
    }
    let mut trailing = bytes;
    trailing.push(0);
    assert!(matches!(
        Spectrogram::try_from(trailing.as_slice()),
        Err(BlobError::Corrupt)
    ));
}

#[kithara::test]
#[case(0)]
#[case(107)]
#[case(109)]
#[case(216)]
fn wrong_row_count_is_corrupt(#[case] rows: u32) {
    let body = cells(1);
    let bytes = wire(rows, 1, &body);
    assert!(matches!(
        Spectrogram::try_from(bytes.as_slice()),
        Err(BlobError::Corrupt)
    ));
}

#[kithara::test]
fn oversized_columns_are_refused() {
    let columns = Spectrogram::MAX_COLUMNS + 1;
    let mut bytes = wire(108, u32::try_from(columns).expect("bounded count"), &[]);
    bytes.resize(12 + columns * Spectrogram::ROWS, 0);
    assert_eq!(
        Spectrogram::try_from((columns, Vec::new())).expect_err("count exceeds the limit"),
        SpectrogramError::TooLarge
    );
    assert!(matches!(
        Spectrogram::try_from(bytes.as_slice()),
        Err(BlobError::Corrupt)
    ));
}

#[kithara::test]
fn bytes_and_caller_data_admit_the_same_geometry() {
    let rows = u32::try_from(Spectrogram::ROWS).expect("row count fits in u32");
    for columns in [0_usize, 1, 2] {
        for len in [0, 107, 108, 109, 216, 217] {
            let body = vec![7; len];
            let caller = Spectrogram::try_from((columns, body.clone()));
            let decoded = Spectrogram::try_from(
                wire(
                    rows,
                    u32::try_from(columns).expect("column count fits in u32"),
                    &body,
                )
                .as_slice(),
            );
            let admitted = len == columns * Spectrogram::ROWS;
            assert_eq!(caller.is_ok(), admitted);
            assert_eq!(decoded.is_ok(), admitted);
            if !admitted {
                assert_eq!(caller, Err(SpectrogramError::Shape));
            }
            assert_eq!(caller.ok(), decoded.ok());
        }
    }
}

#[kithara::test]
fn rows_are_equal_tempered_semitones_from_c1() {
    let c1 = Spectrogram::row_hz(0).expect("C1 is row 0");
    let a4 = Spectrogram::row_hz(45).expect("A4 is row 45");
    let b9 = Spectrogram::row_hz(107).expect("B9 is row 107");
    assert!((a4 - 440.0).abs() < 1e-9);
    assert!((c1 - 32.703_195_662_574_83).abs() < 1e-9);
    assert!(b9 > a4);
    assert!(Spectrogram::row_hz(Spectrogram::ROWS).is_none());
    let semitone = 2.0_f64.powf(1.0 / 12.0);
    let mut previous = c1;
    for row in 1..Spectrogram::ROWS {
        let hz = Spectrogram::row_hz(row).expect("row is inside C1 through B9");
        assert!(hz > previous);
        assert!((hz / previous - semitone).abs() < 1e-12);
        previous = hz;
    }
    for row in 0..Spectrogram::ROWS - 12 {
        let low = Spectrogram::row_hz(row).expect("row is inside C1 through B9");
        let octave = Spectrogram::row_hz(row + 12).expect("octave row is inside C1 through B9");
        assert!((octave / low - 2.0).abs() < 1e-12);
    }
}
