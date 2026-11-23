use fc_docparse::{DocParser, ParseOptions, SourceHint};
#[test]
fn dump() {
    // A dev-only dumper: set DUMP_DIR to print the parse of every file in it. Not part of the
    // suite's assertions, so it is a no-op (not a failure) when the variable is unset.
    let Ok(dir) = std::env::var("DUMP_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    let opts = ParseOptions::default();
    for name in names {
        let bytes = std::fs::read(dir.join(&name)).unwrap();
        println!("=================== {name}");
        match DocParser::new().parse_bytes(&bytes, SourceHint::filename(&name), &opts) {
            Ok(doc) => println!(
                "{:?} {:?} warnings={:?}\n{}",
                doc.format, doc.metadata.title, doc.warnings, doc.markdown
            ),
            Err(e) => println!("ERROR: {e}"),
        }
    }
}
