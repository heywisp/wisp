#[path = "../../../tests/support/purity.rs"]
mod purity;

use purity::{
    TEST_MODULES, all_sources, assert_scanner_catches, assert_sources_pure,
    assert_test_modules_are_files, non_test_code,
};

#[test]
fn the_scanner_catches_what_it_looks_for() {
    assert_scanner_catches(&[], &[]);
}

#[test]
fn wisp_tool_text_does_no_io_reads_no_clock_and_installs_no_hook() {
    assert_sources_pure(3, &[], non_test_code);
}

#[test]
fn every_test_module_is_a_separate_file() {
    assert_test_modules_are_files(&TEST_MODULES, &all_sources(3));
}
