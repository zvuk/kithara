use kithara::file::FileSrc;

#[kithara::test(native)]
fn readme_file_example() {
    let src = FileSrc::Local(std::path::PathBuf::from("track.mp3"));
    assert!(matches!(src, FileSrc::Local(_)));
}
