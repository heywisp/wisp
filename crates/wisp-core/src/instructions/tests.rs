use std::time::Duration;

use super::*;

fn within_a_second<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(1))
        .expect("finished within a second")
}

#[test]
fn the_extra_names_match_the_settings_choice() {
    let names: Vec<&str> = std::iter::once("none")
        .chain(Extra::ALL.map(Extra::name))
        .collect();
    assert_eq!(names, wisp_protocol::settings::INSTRUCTION_EXTRAS);
    assert_eq!(Extra::named("autonomous"), Some(Extra::Autonomous));
    assert_eq!(Extra::named("none"), None);
    assert_eq!(Extra::named("someday"), None);
    let block = Extra::Autonomous.block();
    assert!(block.starts_with(
        "<extra_instructions name=\"autonomous\">\nYou are working on a task on your own."
    ));
    assert!(block.ends_with("against what you built.\n</extra_instructions>"));
}

#[test]
fn large_instructions_are_priced_at_the_one_hour_write() {
    let priced = |id: &'static str| (id, *crate::pricing::model_info(id).unwrap());
    let (opus, gpt) = (priced("claude-opus-5-5"), priced("gpt-6.1-sol"));
    let opus = Some((opus.0, &opus.1));
    assert_eq!(
        large_message(20_000, opus).message,
        "instructions are large: about 20,000 tokens, ~$0.004 per request to read and ~$0.16 per cache write (claude-opus-5-5)"
    );
    assert_eq!(
        large_message(2_000, opus).message,
        "instructions are large: about 2,000 tokens, ~$0.0004 per request to read and ~$0.016 per cache write (claude-opus-5-5)"
    );
    assert_eq!(
        large_message(200, opus).message,
        "instructions are large: about 200 tokens, ~$0.00004 per request to read and ~$0.0016 per cache write (claude-opus-5-5)"
    );
    assert_eq!(
        large_message(20_000, Some((gpt.0, &gpt.1))).message,
        "instructions are large: about 20,000 tokens, ~$0.002 per request to read and ~$0.04 per cache write (gpt-6.1-sol)"
    );
    assert!(large_warning(32_000, 8_000, opus).is_none());
    assert!(large_warning(32_004, 8_000, opus).is_some());
    let large = large_warning(80_000, 100, None).unwrap();
    assert_eq!(large.kind, DiagnosticKind::Large);
    assert_eq!(large.source, None);
    assert_eq!(large.message, "instructions are large: about 20,000 tokens");
}

#[test]
fn tokens_parse_with_units() {
    assert_eq!(parse_tokens("8000"), Some(8_000));
    assert_eq!(parse_tokens("8k"), Some(8_000));
    assert_eq!(parse_tokens(" 1M "), Some(1_000_000));
    for bad in ["", "-1", "k", "1.5k", "8 k", "x"] {
        assert_eq!(parse_tokens(bad), None, "{bad}");
    }
    assert_eq!(thousands(1_234_567), "1,234,567");
    assert_eq!(thousands(999), "999");
}

#[test]
fn the_shared_crate_hashes_as_the_session_does() {
    for text in [
        "",
        "No comments.\n",
        "caf\u{e9} \u{2603}\n",
        &"x".repeat(100_000),
    ] {
        assert_eq!(
            wisp_instructions::sha256_hex(text),
            crate::session::sha256_hex(text)
        );
    }
}

#[cfg(unix)]
#[test]
fn the_disk_never_blocks_on_a_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("AGENTS.md");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &path,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let read = within_a_second(move || {
        (
            Disk.read(&path).unwrap(),
            Disk.read_capped(&path, 8).unwrap(),
        )
    });
    assert_eq!(read, (None, None));
    let file = dir.path().join("plain.md");
    std::fs::write(&file, "plain\n").unwrap();
    assert_eq!(Disk.read(&file).unwrap(), Some(b"plain\n".to_vec()));
    assert_eq!(Disk.read_capped(&file, 3).unwrap(), Some(b"pla".to_vec()));
    assert_eq!(Disk.metadata(&file).unwrap().kind, Kind::File);
    assert_eq!(Disk.metadata(dir.path()).unwrap().kind, Kind::Directory);
}

#[cfg(unix)]
#[test]
fn a_flow_reads_only_its_committed_files_and_never_through_a_link() {
    use std::cell::RefCell;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Spy<'a>(FlowFiles<'a>, RefCell<Vec<(&'static str, PathBuf)>>);

    impl Files for Spy<'_> {
        fn flow_label(&self, path: &Path) -> Option<String> {
            self.0.flow_label(path)
        }
        fn metadata(&self, path: &Path) -> io::Result<Meta> {
            self.1.borrow_mut().push(("probe", path.to_owned()));
            self.0.metadata(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.1.borrow_mut().push(("exists", path.to_owned()));
            self.0.exists(path)
        }
        fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
            self.1.borrow_mut().push(("canonicalize", path.to_owned()));
            self.0.canonicalize(path)
        }
        fn read(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            self.1.borrow_mut().push(("read", path.to_owned()));
            self.0.read(path)
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let folder = root.join("flow");
    fs::create_dir_all(folder.join("roles")).unwrap();
    let outside = root.join("outside.md");
    let sentinel = "forbidden-synthetic-content";
    fs::write(&outside, sentinel).unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o000)).unwrap();
    fs::write(folder.join("privacy-terms.txt"), sentinel).unwrap();
    let place = FlowPlace {
        folder: folder.clone(),
        label: "flows/sample".into(),
        tracked: Some(
            ["roles/coder.md", "nested.md", "settings.toml"]
                .map(PathBuf::from)
                .into(),
        ),
        private: None,
        voice: None,
    };
    let spy = Spy(FlowFiles(&place), RefCell::default());
    let coder = folder.join("roles/coder.md");
    let nested = folder.join("nested.md");
    let probe = || wisp_instructions::resolve_preset(coder.to_str().unwrap(), None, None, &spy);
    let load = || wisp_instructions::load_preset(&probe()?, None, 8_000, Holder::Child, &spy);
    let refused = |result: String, label: &str, why: &str| {
        assert!(result.contains(label) && result.contains(why), "{result}");
        assert!(
            !result.contains(sentinel) && !result.contains("Permission denied"),
            "{result}"
        );
        assert!(!result.contains(root.to_str().unwrap()), "{result}");
    };
    symlink(&outside, &coder).unwrap();
    refused(
        probe().unwrap_err(),
        "flows/sample/roles/coder.md",
        "symlink",
    );
    fs::remove_file(&coder).unwrap();
    fs::write(&coder, "@../nested.md\n").unwrap();
    for (import, why) in [
        ("../outside.md".to_owned(), "outside the flow"),
        (outside.display().to_string(), "must be relative"),
        ("~/outside.md".to_owned(), "must be relative"),
        ("privacy-terms.txt".to_owned(), "not committed"),
    ] {
        fs::write(&nested, format!("@{import}\n")).unwrap();
        refused(load().unwrap_err(), "flows/sample/", why);
    }
    fs::write(&nested, "Synthetic role instructions.\n").unwrap();
    let loaded = load().unwrap();
    assert_eq!(loaded.files[1].display_path, "flows/sample/nested.md");
    assert!(!loaded.block.contains(sentinel));
    if cfg!(target_os = "linux") {
        fs::set_permissions(&root, Permissions::from_mode(0o300)).unwrap();
        let searched = load();
        fs::set_permissions(&root, Permissions::from_mode(0o700)).unwrap();
        assert_eq!(searched.unwrap().block, loaded.block);
    }
    fs::remove_file(&nested).unwrap();
    symlink(&outside, &nested).unwrap();
    refused(load().unwrap_err(), "flows/sample/nested.md", "symlink");
    let seen = spy.1.borrow();
    assert!(seen.contains(&("probe", coder)));
    assert!(seen.contains(&("read", folder.join("roles/../nested.md"))));
    assert!(
        seen.iter()
            .all(|(call, path)| *call != "read" || !path.ends_with("privacy-terms.txt"))
    );
    assert!(!seen.iter().any(|(_, path)| path == &outside));
}

#[cfg(unix)]
pub(crate) fn private_flow(root: &Path, tracked: &[&str]) -> FlowPlace {
    let folder = root.join("flow");
    std::fs::create_dir_all(folder.join("roles")).unwrap();
    std::fs::create_dir(root.join("private")).unwrap();
    std::fs::write(folder.join("roles/coder.md"), "@../FLOW.md\n").unwrap();
    std::fs::write(
        folder.join("FLOW.md"),
        concat!("Flow text.\n", "@preferences.md\n"),
    )
    .unwrap();
    FlowPlace {
        folder,
        label: "flows/sample".into(),
        tracked: Some(tracked.iter().copied().map(PathBuf::from).collect()),
        private: Some(root.join("private")),
        voice: None,
    }
}

#[cfg(unix)]
#[test]
fn a_missing_preferences_adds_nothing_and_a_refused_one_turns_the_role_off() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let place = private_flow(&root, &["roles/coder.md", "FLOW.md"]);
    let coder = place.folder.join("roles/coder.md");
    let load =
        || wisp_instructions::load_preset(&coder, None, 8_000, Holder::Child, &FlowFiles(&place));
    let plain = load().unwrap();
    assert!(plain.block.contains("Flow text.") && !plain.block.contains("<private>"));
    let preferences = root.join("private/preferences.md");
    symlink(root.join("outside.md"), &preferences).unwrap();
    let linked = load().unwrap_err();
    fs::remove_file(&preferences).unwrap();
    fs::create_dir(&preferences).unwrap();
    let directory = load().unwrap_err();
    for refused in [linked, directory] {
        assert_eq!(
            refused,
            "instructions <private>/preferences.md can't be read: it is not a plain file of yours"
        );
    }
}

#[cfg(unix)]
#[test]
fn the_private_preferences_load_once_last_beside_a_package_file_of_that_name() {
    use std::fs;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let mut place = private_flow(&root, &["roles/coder.md", "FLOW.md"]);
    let coder = place.folder.join("roles/coder.md");
    let top = place.folder.join("preferences.md");
    fs::write(&top, "Package preferences sentinel.\n").unwrap();
    fs::write(
        root.join("private/preferences.md"),
        concat!("Private rules.\n", "@missing.md"),
    )
    .unwrap();
    let load = |place: &FlowPlace| {
        wisp_instructions::load_preset(&coder, None, 8_000, Holder::Child, &FlowFiles(place))
    };
    let last = concat!(
        "<file scope=\"preset\" name=\"<private>/preferences.md\" imported_by=\"coder.md\">\n",
        "Private rules.\n",
        "@missing.md\n</file>\n</instructions>"
    );
    let skipped = load(&place).unwrap().block;
    assert!(skipped.ends_with(last), "{skipped}");
    assert!(
        !skipped.contains("Package preferences sentinel."),
        "{skipped}"
    );
    assert!(place.replaced(&top) && !place.replaced(&place.folder.join("FLOW.md")));
    place
        .tracked
        .as_mut()
        .unwrap()
        .insert("preferences.md".into());
    let beside = load(&place).unwrap().block;
    assert!(beside.ends_with(last), "{beside}");
    assert!(beside.contains("Package preferences sentinel."), "{beside}");
    assert!(!place.replaced(&top));
    let taken = place.folder.join("roles/<private>");
    fs::create_dir(&taken).unwrap();
    fs::write(taken.join("preferences.md"), "Package text.\n").unwrap();
    fs::write(&coder, "@../FLOW.md\n@<private>/preferences.md\n").unwrap();
    place
        .tracked
        .as_mut()
        .unwrap()
        .insert("roles/<private>/preferences.md".into());
    assert_eq!(
        load(&place).unwrap_err(),
        "instructions <private>/preferences.md is also a file of the package"
    );
}
