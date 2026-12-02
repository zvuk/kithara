use std::{
    fs::{self, File, OpenOptions},
    io::Error,
    path::PathBuf,
};

use clap::Parser;
use kithara_pack::{Limits, Writer};

#[derive(Parser)]
#[command(about = "Build a deterministic resource pack from explicitly ordered files")]
struct Args {
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    root: PathBuf,
    #[arg(required = true)]
    files: Vec<String>,
    #[arg(long, default_value_t = 64 * 1024 * 1024)]
    max_entry_bytes: u64,
    #[arg(long, default_value_t = 256 * 1024 * 1024)]
    max_payload_bytes: u64,
    #[arg(long, default_value_t = 4096)]
    max_entries: usize,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let root = args.root.canonicalize()?;
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args.output)?;
    let result = (|| {
        let mut writer = Writer::new(
            output,
            Limits {
                entries: args.max_entries,
                entry_bytes: args.max_entry_bytes,
                payload_bytes: args.max_payload_bytes,
            },
        );
        for name in &args.files {
            let path = root.join(name).canonicalize()?;
            if !path.starts_with(&root) {
                return Err(Error::other("resource escapes root").into());
            }
            let file = File::open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(Error::other("resource is not a regular file").into());
            }
            writer.append(name, metadata.len(), file)?;
        }
        writer.finish()?.sync_all()?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })();
    if result.is_err() {
        fs::remove_file(args.output)?;
    }
    result
}
