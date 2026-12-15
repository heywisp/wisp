use std::fs;

use super::*;

#[cfg(unix)]
#[test]
fn a_flow_package_holds_no_accounts_and_names_only_its_own_files() {
    use std::os::unix::fs::symlink;

    let scratch = crate::scratch_dir("flow-package");
    let root = scratch.root.canonicalize().unwrap();
    let folder = root.join("flow");
    fs::create_dir(&folder).unwrap();
    let settings = folder.join("settings.toml");
    let label = Path::new("flows/sample");
    for key in ["model = 'm'", "endpoint = 'api'", "fallback = []"] {
        fs::write(&settings, format!("[agents.presets.brain]\n{key}\n")).unwrap();
        let e = package(&folder, label).unwrap_err();
        assert!(
            e.contains("can't name endpoint, model or fallback"),
            "{key}: {e}"
        );
    }
    let absolute = format!(" {} ", root.join("OUTSIDE.md").display());
    for path in [
        "../OUTSIDE.md",
        " ../OUTSIDE.md ",
        " ~/OUTSIDE.md ",
        &absolute,
    ] {
        fs::write(
            &settings,
            format!("[agents.presets.brain]\ndescription = 'Teach'\ninstructions = '{path}'\n"),
        )
        .unwrap();
        let e = package(&folder, label).unwrap_err();
        assert!(e.contains("outside the flow folder"), "{e}");
        assert!(!e.contains(root.to_str().unwrap()), "{e}");
    }
    fs::remove_file(&settings).unwrap();
    let outside = root.join("OUTSIDE.md");
    fs::write(&outside, "preset = 'synthetic-sentinel'\n").unwrap();
    symlink(&outside, &settings).unwrap();
    #[cfg(target_os = "linux")]
    let watch = watch_opens(&outside);
    let e = package(&folder, label).unwrap_err();
    assert!(e.starts_with("flows/sample/settings.toml:"), "{e}");
    assert!(
        e.contains("symlink") && !e.contains("synthetic-sentinel"),
        "{e}"
    );
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::inotify;
        let mut buf = [std::mem::MaybeUninit::uninit(); 512];
        let mut events = inotify::Reader::new(&watch, &mut buf);
        assert!(matches!(events.next(), Err(rustix::io::Errno::AGAIN)));
        fs::File::open(&outside).unwrap();
        assert!(events.next().is_ok(), "the control open was not seen");
    }
    let linked = root.join("linked");
    symlink(&folder, &linked).unwrap();
    assert!(package(&linked, label).unwrap_err().contains("symlink"));
}

#[cfg(target_os = "linux")]
fn watch_opens(path: &Path) -> rustix::fd::OwnedFd {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

    let watch = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK).unwrap();
    inotify::add_watch(&watch, path, WatchFlags::OPEN).unwrap();
    watch
}
