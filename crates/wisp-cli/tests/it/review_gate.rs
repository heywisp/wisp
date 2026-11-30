#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test on any file or process error"
)]

use crate::support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::WISP;
use support::git::Repo;
use support::home::{command_in, err, out, run};

const TABLE: &str = include_str!("../../../../.wisp/flow.toml");

const URL: &str = "git@github.com:example/wisp.git";

const ZERO: &str = "0000000000000000000000000000000000000000";

const ONE: &[(&str, &str)] = &[("review", "claude-opus-5-5")];

const FULL: &[(&str, &str)] = &[
    ("review", "claude-opus-5-5"),
    ("review", "gpt-6.2-astra"),
    ("signoff", "claude-fable-5-2"),
];

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

fn copy_folder(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct Lane {
    repo: Repo,
    path: String,
}

impl Lane {
    fn new(name: &str, table: Option<&str>) -> Lane {
        let repo = Repo::new(name);
        repo.write("docs/a.md", "a\n");
        repo.write("docs/b.md", "b\n");
        if let Some(table) = table {
            repo.write(".wisp/flow.toml", table);
        }
        let tools = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools");
        copy_folder(&tools, &repo.work.join("tools"));
        repo.commit("base");
        repo.git(&["push", "origin", "main"]);
        let root = repo.git(&["rev-list", "--max-parents=0", "HEAD"]);
        repo.git(&["config", "wisp.githubroot", &root]);
        let notes = repo.home.dir("notes");
        repo.git(&["config", "wisp.notes", &notes.display().to_string()]);
        let bin = repo.home.dir("bin");
        let wrapper = bin.join("wisp");
        let script = format!(
            "#!/bin/sh\n[ -z \"${{GH_TOKEN+x}}${{GH+x}}\" ] || exit 99\nexec '{WISP}' \"$@\"\n"
        );
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Lane { repo, path }
    }

    fn change(&self, branch: &str, on: &str, edits: &[(&str, &str)]) -> (PathBuf, String) {
        let dir = self.repo.home.file(branch);
        let place = dir.display().to_string();
        self.repo
            .git(&["worktree", "add", "-q", "-b", branch, &place, on]);
        for (path, text) in edits {
            let file = dir.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        self.repo.git_in(&dir, &["add", "-A"]);
        self.repo.git_in(&dir, &["commit", "-q", "-m", branch]);
        let head = self.repo.git_in(&dir, &["rev-parse", "HEAD"]);
        (dir, head)
    }

    fn record(
        &self,
        commit: &str,
        route: &str,
        chosen_by: Option<&str>,
        approvals: &[(&str, &str)],
    ) {
        let tree = self.repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]);
        let base = self.repo.git(&["rev-parse", &format!("{commit}^")]);
        let mut text = format!(
            "base = {base:?}\ntree = {tree:?}\nauthors = [\"gemini-4-neon-xhigh\"]\nroute = {route:?}\n"
        );
        if let Some(chooser) = chosen_by {
            text.push_str(&format!("chosen_by = {chooser:?}\n"));
        }
        for (stage, model) in approvals {
            text.push_str(&format!(
                "[[approval]]\nstage = {stage:?}\nmodel = {model:?}\n"
            ));
        }
        self.repo
            .home
            .write(&format!("notes/reviews/{tree}.toml"), &text);
    }

    fn exec(&self, dir: &Path, program: &str, args: &[&str], stdin: &str) -> Output {
        let program = self.repo.work.join(program);
        run(
            command_in(&self.repo.home.0, program)
                .current_dir(dir)
                .env("PATH", &self.path)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GH_TOKEN", "CANARY")
                .env("GH", "CANARY")
                .args(args),
            stdin,
        )
    }

    fn gate(&self, args: &[&str]) -> Output {
        self.exec(&self.repo.work, "tools/review-gate.sh", args, "")
    }

    fn hook(&self, dir: &Path, local: &str, oid: &str, remote: &str) -> Output {
        let stdin = format!("{local} {oid} {remote} {ZERO}\n");
        self.exec(dir, "tools/hooks/pre-push", &["origin", URL], &stdin)
    }

    fn marked(&self, branch: &str, commit: &str, approvals: &[(&str, &str)]) {
        self.record(commit, "full", None, approvals);
        let marked = self.gate(&["mark", branch, commit]);
        assert_eq!(code(&marked), 0, "{}{}", out(&marked), err(&marked));
    }

    fn refused(&self, output: &Output, wanted: &str) {
        assert_eq!(code(output), 1, "{}{}", out(output), err(output));
        let text = format!("{}{}", out(output), err(output));
        assert!(text.contains(wanted), "{text}");
    }

    fn passes(&self, dir: &Path, branch: &str, commit: &str) {
        let pushed = self.hook(dir, "HEAD", commit, &format!("refs/heads/{branch}"));
        assert_eq!(code(&pushed), 0, "{}", err(&pushed));
    }
}

#[test]
fn a_tiny_change_goes_through_the_gate_on_its_one_review() {
    let lane = Lane::new("tiny", Some(TABLE));
    let (dir, commit) = lane.change("tiny", "origin/main", &[("docs/a.md", "changed\n")]);
    let tree = lane.repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]);
    let unrecorded = lane.gate(&["mark", "tiny", &commit]);
    lane.refused(
        &unrecorded,
        &format!("no review record for tree {}", &tree[..12]),
    );
    let unmarked = lane.hook(&dir, "HEAD", &commit, "refs/heads/tiny");
    lane.refused(&unmarked, "Not pushing: no review is marked for tiny");

    lane.marked("tiny", &commit, ONE);
    let checked = lane.gate(&["check", "tiny", &commit, "origin/main"]);
    assert_eq!(code(&checked), 0, "{}", out(&checked));
    assert_eq!(
        out(&checked).trim(),
        format!(
            "normal, route full: 1 review on record for tree {}",
            &tree[..12]
        )
    );
    for local in ["HEAD", commit.as_str(), "refs/heads/tiny-2"] {
        let pushed = lane.hook(&dir, local, &commit, "refs/heads/tiny");
        assert_eq!(code(&pushed), 0, "{local}: {}", err(&pushed));
    }
    let to_main = lane.hook(&dir, "HEAD", &commit, "refs/heads/main");
    lane.refused(&to_main, "Not pushing: ");
    let delete = lane.hook(&dir, "(delete)", ZERO, "refs/heads/tiny");
    assert_eq!(code(&delete), 0, "{}", err(&delete));

    let (_, local) = lane.change("local", "origin/main", &[("docs/b.md", "local\n")]);
    let (_, child) = lane.change("child", &local, &[("docs/a.md", "child\n")]);
    lane.record(&child, "full", None, ONE);
    let unpushed = lane.gate(&["mark", "child", &child]);
    lane.refused(&unpushed, "is not on origin");

    let (_, own) = lane.change("own", "origin/main", &[("docs/b.md", "own\n")]);
    lane.record(&own, "full", None, &[("review", "gemini-4-neon-high")]);
    let refused = lane.gate(&["mark", "own", &own]);
    lane.refused(
        &refused,
        "a review ran on gemini-4-neon-high, the author's model (gemini-4-neon)",
    );
}

#[test]
fn a_careful_change_waits_for_its_whole_route() {
    let lane = Lane::new("careful", Some(TABLE));
    let needs =
        "needs 2 reviews and a sign-off (careful, route full); this tree has 1 review on record";
    for (branch, path) in [
        ("flow", ".github/workflows/ci.yml"),
        ("tool", "tools/extra.sh"),
    ] {
        let (_, commit) = lane.change(branch, "origin/main", &[(path, "changed\n")]);
        lane.record(&commit, "full", None, ONE);
        let short = lane.gate(&["mark", branch, &commit]);
        lane.refused(&short, &format!("{path} {needs}"));
        lane.marked(branch, &commit, FULL);
        let tree = lane.repo.git(&["rev-parse", &format!("{commit}^{{tree}}")]);
        let passed = lane.gate(&["check", branch, &commit, "origin/main"]);
        assert_eq!(
            out(&passed).trim(),
            format!(
                "careful, route full: 2 reviews and a sign-off on record for tree {}",
                &tree[..12]
            )
        );
    }
    let (_, commit) = lane.change("route", "origin/main", &[("tools/route.sh", "x\n")]);
    lane.record(&commit, "review-only", Some("main"), &ONE[..1]);
    let by_main = lane.gate(&["mark", "route", &commit]);
    lane.refused(
        &by_main,
        "route review-only is not allowed for careful when chosen by main",
    );
    lane.record(&commit, "review-only", Some("user"), &ONE[..1]);
    let by_user = lane.gate(&["mark", "route", &commit]);
    assert_eq!(code(&by_user), 0, "{}{}", out(&by_user), err(&by_user));
    assert!(
        out(&by_user).starts_with("careful, route review-only: 1 review on record for tree "),
        "{}",
        out(&by_user)
    );
}

#[test]
fn a_replayed_push_carries_only_the_reviewed_change() {
    let lane = Lane::new("replay", Some(TABLE));
    let m0 = lane.repo.git(&["rev-parse", "origin/main"]);
    let (dir, c) = lane.change("plain", "origin/main", &[("docs/a.md", "edited\n")]);
    lane.marked("plain", &c, ONE);
    lane.repo.write("docs/b.md", "moved\n");
    lane.repo.commit("main moves");
    lane.repo.git(&["push", "origin", "main"]);
    let behind = lane.gate(&["check", "plain", &c, "origin/main"]);
    lane.refused(&behind, "holds more or less than the reviewed change");
    lane.passes(&dir, "plain", &c);
    lane.repo
        .git_in(&dir, &["rebase", "-q", "--onto", "origin/main", &m0]);
    let r = lane.repo.git_in(&dir, &["rev-parse", "HEAD"]);
    let replayed = lane.gate(&["check", "plain", &r, "origin/main"]);
    assert_eq!(code(&replayed), 0, "{}", out(&replayed));
    lane.passes(&dir, "plain", &r);
    lane.repo
        .git(&["update-ref", "refs/remotes/origin/plain", &r]);
    let pushed_once = lane.gate(&["check", "plain", &r]);
    assert_eq!(code(&pushed_once), 0, "{}", out(&pushed_once));
    fs::write(dir.join("docs/b.md"), "moved\nextra\n").unwrap();
    lane.repo
        .git_in(&dir, &["commit", "-q", "-a", "--amend", "-m", "extra"]);
    let x = lane.repo.git_in(&dir, &["rev-parse", "HEAD"]);
    let extra = lane.gate(&["check", "plain", &x, "origin/main"]);
    lane.refused(&extra, "holds more or less than the reviewed change");
    let pushed = lane.hook(&dir, "HEAD", &x, "refs/heads/plain");
    lane.refused(&pushed, "Not pushing: ");

    let (_, a) = lane.change("ahead", "origin/main", &[("docs/new.md", "one\ntwo\n")]);
    lane.repo
        .git(&["update-ref", "refs/remotes/origin/ahead", &a]);
    let stacked = [
        ("docs/new.md", "one\nTWO\nthree\n"),
        ("docs/more.md", "m\n"),
    ];
    let (sdir, b) = lane.change("stack", &a, &stacked);
    lane.marked("stack", &b, ONE);
    let (odir, o) = lane.change("other", &a, &[("docs/other.md", "o\n")]);
    lane.marked("other", &o, ONE);
    let on_ahead = lane.gate(&["check", "stack", &b, &a]);
    assert_eq!(code(&on_ahead), 0, "{}", out(&on_ahead));
    lane.passes(&sdir, "stack", &b);
    let before_push = lane.gate(&["check", "stack", &b]);
    assert_eq!(code(&before_push), 0, "{}", out(&before_push));
    lane.repo
        .git(&["update-ref", "refs/remotes/origin/stack", &b]);
    let after_push = lane.gate(&["check", "stack", &b]);
    assert_eq!(code(&after_push), 0, "{}", out(&after_push));
    let unmerged = lane.gate(&["check", "stack", &b, "origin/main"]);
    lane.refused(&unmerged, "is not in");
    lane.repo
        .git_in(&odir, &["rebase", "-q", "--onto", "origin/main", &a]);
    let without = lane.repo.git_in(&odir, &["rev-parse", "HEAD"]);
    let alone = lane.gate(&["check", "other", &without, "origin/main"]);
    lane.refused(&alone, "is not in");

    lane.repo.write("docs/new.md", "one\ntwo\n");
    lane.repo.commit("squash ahead");
    lane.repo.git(&["push", "origin", "main"]);
    let after_squash = lane.gate(&["check", "stack", &b]);
    assert_eq!(code(&after_squash), 0, "{}", out(&after_squash));
    for (branch, folder, reviewed) in [("stack", &sdir, &b), ("other", &odir, &o)] {
        lane.repo
            .git_in(folder, &["reset", "-q", "--hard", reviewed]);
        lane.repo
            .git_in(folder, &["rebase", "-q", "--onto", "origin/main", &a]);
        let restacked = lane.repo.git_in(folder, &["rev-parse", "HEAD"]);
        let merged = lane.gate(&["check", branch, &restacked, "origin/main"]);
        assert_eq!(code(&merged), 0, "{branch}: {}", out(&merged));
        lane.passes(folder, branch, &restacked);
        lane.repo.git(&[
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            &restacked,
        ]);
        let pushed = lane.gate(&["check", branch, &restacked]);
        assert_eq!(code(&pushed), 0, "{branch}: {}", out(&pushed));
    }
    let head = lane.repo.git_in(&sdir, &["rev-parse", "HEAD"]);
    lane.repo
        .git(&["update-ref", "-d", "refs/remotes/origin/ahead"]);
    let pruned = lane.gate(&["check", "stack", &head, "origin/main"]);
    assert_eq!(code(&pruned), 0, "{}", out(&pruned));

    let two = [("docs/n2.md", "x\ny\n"), ("docs/n3.md", "p\n")];
    let (_, a2) = lane.change("ahead2", "origin/main", &two);
    lane.repo
        .git(&["update-ref", "refs/remotes/origin/ahead2", &a2]);
    let (ndir, n) = lane.change("late", &a2, &[("docs/n4.md", "q\n")]);
    lane.marked("late", &n, ONE);
    lane.repo.write("docs/n2.md", "x\nZ\n");
    lane.repo.write("docs/n3.md", "p\n");
    lane.repo.commit("squash ahead, altered");
    lane.repo.git(&["push", "origin", "main"]);
    lane.repo
        .git_in(&ndir, &["rebase", "-q", "--onto", "origin/main", &a2]);
    let late = lane.repo.git_in(&ndir, &["rev-parse", "HEAD"]);
    let altered = lane.gate(&["check", "late", &late, "origin/main"]);
    lane.refused(&altered, "is not in");
}

#[test]
fn before_main_has_a_table_the_gate_wants_the_careful_route() {
    let lane = Lane::new("fallback", None);
    let (_, commit) = lane.change("plain", "origin/main", &[("docs/a.md", "changed\n")]);
    lane.record(&commit, "full", None, ONE);
    let short = lane.gate(&["mark", "plain", &commit]);
    lane.refused(
        &short,
        "docs/a.md needs 2 reviews and a sign-off (careful, route full); this tree has 1 review on record",
    );
    lane.marked("plain", &commit, FULL);
}

#[test]
fn the_hook_keeps_refusing_pushes_outside_the_github_history() {
    let lane = Lane::new("hook", Some(TABLE));
    let (dir, c) = lane.change("plain", "origin/main", &[("docs/a.md", "changed\n")]);
    lane.marked("plain", &c, ONE);
    let stdin = format!("HEAD {c} refs/heads/plain {ZERO}\n");
    let gitlab = ["origin", "https://gitlab.com/example/wisp.git"];
    let elsewhere = lane.exec(&dir, "tools/hooks/pre-push", &gitlab, &stdin);
    lane.refused(&elsewhere, "push refused: HEAD; not GitHub");
    let root = lane.repo.git(&["config", "wisp.githubroot"]);
    lane.repo.git(&["config", "--unset", "wisp.githubroot"]);
    let unset = lane.hook(&dir, "HEAD", &c, "refs/heads/plain");
    lane.refused(&unset, "GitHub root is unset");
    lane.repo.git(&["config", "wisp.githubroot", &root]);
    let tree = lane.repo.git(&["rev-parse", "HEAD^{tree}"]);
    let alien = lane.repo.git(&["commit-tree", &tree, "-m", "alien"]);
    let foreign = lane.hook(&dir, "refs/heads/alien", &alien, "refs/heads/alien");
    lane.refused(
        &foreign,
        "push refused: refs/heads/alien; rebase onto the GitHub history",
    );

    lane.repo
        .git(&["tag", "-a", "-m", "release", "v1", "origin/main"]);
    let released = lane.repo.git(&["rev-parse", "v1"]);
    let tag = lane.hook(&dir, "refs/tags/v1", &released, "refs/tags/v1");
    assert_eq!(code(&tag), 0, "{}", err(&tag));
    lane.repo.git(&["tag", "-a", "-m", "next", "v2", &c]);
    let next = lane.repo.git(&["rev-parse", "v2"]);
    let early = lane.hook(&dir, "refs/tags/v2", &next, "refs/tags/v2");
    lane.refused(&early, "Not pushing: refs/tags/v2 is not on origin/main");
    lane.repo
        .git(&["push", "origin", &format!("{c}:refs/heads/main")]);
    let landed = lane.hook(&dir, "refs/tags/v2", &next, "refs/tags/v2");
    assert_eq!(code(&landed), 0, "{}", err(&landed));
}

#[test]
fn the_gate_runs_only_from_a_clean_main_checkout() {
    let lane = Lane::new("clean", Some(TABLE));
    let (_, commit) = lane.change("plain", "origin/main", &[("docs/a.md", "changed\n")]);
    lane.record(&commit, "full", None, ONE);
    let clean = lane.gate(&["mark", "plain", &commit]);
    assert_eq!(code(&clean), 0, "{}{}", out(&clean), err(&clean));
    let cannot = |output: &Output| {
        assert_eq!(code(output), 2, "{}{}", out(output), err(output));
        assert!(
            out(output).contains("clean main checkout"),
            "{}",
            out(output)
        );
    };
    lane.repo.write("tools/extra.sh", "echo extra\n");
    cannot(&lane.gate(&["check", "plain", &commit, "origin/main"]));
    fs::remove_file(lane.repo.work.join("tools/extra.sh")).unwrap();
    lane.repo.write("tools/github-token.sh", "echo changed\n");
    cannot(&lane.gate(&["check", "plain", &commit, "origin/main"]));
    lane.repo.git(&["checkout", "-q", "--", "tools"]);
    lane.repo.git(&["checkout", "-q", "-b", "other"]);
    cannot(&lane.gate(&["check", "plain", &commit, "origin/main"]));
    lane.repo.git(&["checkout", "-q", "main"]);
    let again = lane.gate(&["check", "plain", &commit, "origin/main"]);
    assert_eq!(code(&again), 0, "{}{}", out(&again), err(&again));
    let usage = lane.gate(&["check", "plain"]);
    assert_eq!(code(&usage), 2);
}
