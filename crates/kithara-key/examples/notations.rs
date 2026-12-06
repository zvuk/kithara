use std::{env, error::Error};

use kithara_key::MusicalKey;

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args().skip(1);
    let (Some(notation), Some(label), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: notations <camelot|open-key> <label>".into());
    };
    let key = match notation.as_str() {
        "camelot" => MusicalKey::from_camelot(&label),
        "open-key" => MusicalKey::from_open_key(&label),
        _ => return Err("notation must be camelot or open-key".into()),
    }
    .map_err(|error| format!("{notation} label {label:?}: {error}"))?;

    println!(
        "{key}: Camelot {}, Open Key {}",
        key.camelot(),
        key.open_key()
    );
    Ok(())
}
