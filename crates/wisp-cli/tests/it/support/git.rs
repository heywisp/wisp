use std::path::{Path, PathBuf};
use std::process::Output;

use super::WISP;
use super::home::{Home, command_in, err, out, run};

const IDENTITY: [(&str, &str); 6] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "wisp test"),
    ("GIT_AUTHOR_EMAIL", "user@example.invalid"),
    ("GIT_COMMITTER_NAME", "wisp test"),
    ("GIT_COMMITTER_EMAIL", "user@example.invalid"),
];

pub(crate) struct Repo {
    pub(crate) home: Home,
    pub(crate) work: PathBuf,
}

impl Repo {
    pub(crate) fn new(name: &str) -> Repo {
        let home = Home::bare(name);
        let origin = home.dir("origin.git");
        let work = home.dir("work");
        let repo = Repo { home, work };
        repo.git_in(&origin, &["init", "--bare", "--initial-branch=main"]);
        repo.git(&["init", "--initial-branch=main"]);
        repo.git(&["remote", "add", "origin", &origin.display().to_string()]);
        repo
    }

    pub(crate) fn git_in(&self, dir: &Path, args: &[&str]) -> String {
        let output = run(
            command_in(&self.home.0, "git")
                .current_dir(dir)
                .envs(IDENTITY)
                .args(args),
            "",
        );
        assert!(output.status.success(), "git {args:?}: {}", err(&output));
        out(&output).trim_end().to_owned()
    }

    pub(crate) fn git(&self, args: &[&str]) -> String {
        self.git_in(&self.work, args)
    }

    pub(crate) fn write(&self, path: &str, text: &str) {
        self.home.write(&format!("work/{path}"), text);
    }

    pub(crate) fn commit(&self, message: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }

    pub(crate) fn wisp(&self, args: &[&str]) -> Output {
        run(
            command_in(&self.home.0, WISP)
                .current_dir(&self.work)
                .envs(IDENTITY)
                .args(args),
            "",
        )
    }
}
