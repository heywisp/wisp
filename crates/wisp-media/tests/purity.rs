#[path = "../../../tests/support/purity.rs"]
mod purity;

use std::path::Path;

use purity::{
    SRC, TEST_MODULES, all_sources, assert_scanner_catches, assert_sources_pure,
    assert_test_modules_are_files, non_test_code, relative,
};

const IMAGE_SAVE_WORDS: [&str; 5] = [
    ".save(",
    "save_buffer",
    "save_buffer_with_format",
    "save_with_format",
    "ImageReader::open",
];

const ALLOWED: [(&str, &str, &str); 1] = [(
    "normalise.rs",
    "use std::io::Cursor;",
    "the decoders read from an in-memory cursor over the caller's bytes",
)];

fn checked_code(path: &Path) -> String {
    let name = relative(path);
    let mut code = non_test_code(path);
    for (file, line, _) in ALLOWED {
        if file == name {
            assert_eq!(code.matches(line).count(), 1, "{name}: {line}");
            code = code.replace(line, "");
        }
    }
    code
}

#[test]
fn the_scanner_catches_what_it_looks_for() {
    assert_scanner_catches(
        &IMAGE_SAVE_WORDS,
        &[
            "image.save(\"out.png\")?;",
            "image::save_buffer(p, &raw, 1, 1, colour)?;",
            "save_buffer_with_format(p, &raw, 1, 1, colour, format)?;",
            "image.save_with_format(p, ImageFormat::Png)?;",
            "let reader = ImageReader::open(p)?;",
            "let reader = image::ImageReader::open(p)?;",
        ],
    );
}

#[test]
fn wisp_media_does_no_io_reads_no_clock_and_installs_no_hook() {
    assert_sources_pure(6, &IMAGE_SAVE_WORDS, checked_code);
}

#[test]
fn the_allowed_lines_still_exist() {
    for (file, line, reason) in ALLOWED {
        let text = std::fs::read_to_string(Path::new(SRC).join(file)).unwrap();
        assert!(text.contains(line), "{file}: {line} ({reason}) is gone");
    }
}

#[test]
fn every_test_module_is_a_separate_file() {
    assert_test_modules_are_files(&TEST_MODULES, &all_sources(6));
}
