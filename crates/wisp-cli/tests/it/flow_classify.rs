#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers fail the test on any file or process error"
)]

use crate::support;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Output;

use support::git::Repo;
use support::home::{err, out};

const TABLE: &str = include_str!("../../../../.wisp/flow.toml");

const CAREFUL: &str = "careful: 2 reviews, then a sign-off";

const BUILTIN: &str =
    "careful: 2 reviews on different models, neither the author's, then a sign-off";

const NORMAL: &str = "normal: 1 review";

fn repo(name: &str, table: Option<&str>) -> Repo {
    let repo = Repo::new(name);
    repo.write("docs/a.md", "a\n");
    repo.write("tools/run.sh", "echo run\n");
    repo.write(".github/workflows/ci.yml", "name: ci\n");
    if let Some(table) = table {
        repo.write(".wisp/flow.toml", table);
    }
    repo.commit("base");
    repo.git(&["push", "origin", "main"]);
    repo
}

fn code(output: &Output) -> i32 {
    output.status.code().unwrap_or(-1)
}

fn printed_tree(text: &str) -> String {
    let last = text.lines().last().unwrap();
    last.strip_prefix("  tree ").unwrap().to_owned()
}

fn record(base: &str, tree: &str, authors: &[&str], approvals: &[(&str, &str)]) -> String {
    let mut text =
        format!("base = {base:?}\ntree = {tree:?}\nauthors = {authors:?}\nroute = \"full\"\n");
    for (stage, model) in approvals {
        text.push_str(&format!(
            "[[approval]]\nstage = {stage:?}\nmodel = {model:?}\n"
        ));
    }
    text
}

fn touch(work: &Path, case: &str) {
    let path = |name: &str| work.join(name);
    match case {
        "rename" => fs::rename(path("tools/run.sh"), path("docs/run.sh")).unwrap(),
        "delete" => fs::remove_file(path(".github/workflows/ci.yml")).unwrap(),
        "mode" => fs::set_permissions(
            path(".github/workflows/ci.yml"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap(),
        "link" => symlink("../../docs/a.md", path(".github/workflows/link.yml")).unwrap(),
        "unnamed" => {
            fs::create_dir_all(path("unlisted")).unwrap();
            fs::write(path("unlisted/x.txt"), "x\n").unwrap();
        }
        _ => fs::write(path("docs/a.md"), "edited\n").unwrap(),
    }
}

#[test]
fn a_tiny_change_needs_one_review_and_passes_on_its_record() {
    let repo = repo("tiny", Some(TABLE));
    repo.write("docs/a.md", "changed\n");
    let base = repo.git(&["rev-parse", "HEAD"]);
    let plain = repo.wisp(&["flow", "classify"]);
    assert_eq!(code(&plain), 0, "{}", err(&plain));
    let text = out(&plain);
    assert!(
        text.starts_with(&format!("{NORMAL}\n  docs/a.md\n  tree ")),
        "{text}"
    );
    let tree = printed_tree(&text);
    let check = |authors: &[&str], approvals: &[(&str, &str)]| {
        let file = repo
            .home
            .write("record.toml", &record(&base, &tree, authors, approvals));
        repo.wisp(&["flow", "classify", "--reviews", &file.display().to_string()])
    };
    let author = ["gemini-4-neon-xhigh"];
    let line = format!(
        "normal, route full: 1 review on record for tree {}",
        &tree[..12]
    );
    for review in ["claude-opus-5-5", "gemini-4-neon-low", "claude-opus-5.5"] {
        let passed = check(&author, &[("review", review)]);
        assert_eq!(code(&passed), 0, "{}", err(&passed));
        assert_eq!(out(&passed).trim(), line);
    }
    let none = check(&author, &[]);
    assert_eq!(code(&none), 1);
    assert_eq!(
        out(&none).trim(),
        "docs/a.md needs 1 review (normal, route full); this tree has 0 reviews on record"
    );
    let missing = repo.wisp(&["flow", "classify", "--reviews", "missing.toml"]);
    assert_eq!(code(&missing), 2);
    assert!(err(&missing).starts_with("wisp: the review record cannot be read"));
}

#[test]
fn every_name_a_change_touches_counts() {
    let repo = repo("names", Some(TABLE));
    let routes = "\n  shorter routes: one-review";
    let cases = [
        ("rename", format!("{CAREFUL}\n  tools/run.sh{routes}")),
        (
            "delete",
            format!("{CAREFUL}\n  .github/workflows/ci.yml{routes}"),
        ),
        (
            "mode",
            format!("{CAREFUL}\n  .github/workflows/ci.yml{routes}"),
        ),
        (
            "link",
            format!("{CAREFUL}\n  .github/workflows/link.yml{routes}"),
        ),
        (
            "unnamed",
            format!("{CAREFUL}\n  unlisted/x.txt (no rule names it){routes}"),
        ),
        ("docs", format!("{NORMAL}\n  docs/a.md\n  tree ")),
    ];
    for (case, expected) in cases {
        touch(&repo.work, case);
        let output = repo.wisp(&["flow", "classify"]);
        assert_eq!(code(&output), 0, "{case}: {}", err(&output));
        let text = out(&output);
        assert!(text.starts_with(&expected), "{case}: {text}");
        repo.git(&["reset", "--hard", "-q"]);
        repo.git(&["clean", "-fdq"]);
    }
}

#[test]
fn without_a_table_on_main_every_change_is_careful_and_a_broken_table_stops_the_check() {
    let bare = repo("fallback", None);
    bare.write("docs/a.md", "changed\n");
    let output = bare.wisp(&["flow", "classify"]);
    assert_eq!(code(&output), 0, "{}", err(&output));
    let text = out(&output);
    assert!(
        text.starts_with(&format!(
            "{BUILTIN}\n  docs/a.md (no rule names it)\n  tree "
        )),
        "{text}"
    );
    assert!(!text.contains("shorter routes"), "{text}");
    let base = bare.git(&["rev-parse", "HEAD"]);
    let tree = printed_tree(&text);
    let approvals = [("review", "gemini-4-neon-high")];
    let held = record(&base, &tree, &["gemini-4-neon-xhigh"], &approvals);
    let file = bare.home.write("record.toml", &held);
    let own = bare.wisp(&["flow", "classify", "--reviews", &file.display().to_string()]);
    assert_eq!(code(&own), 1);
    assert_eq!(
        out(&own).trim(),
        "a review ran on gemini-4-neon-high, the author's model (gemini-4-neon)"
    );

    let broken = repo("broken", Some("[colour]\nname = 1\n"));
    let output = broken.wisp(&["flow", "classify"]);
    assert_eq!(code(&output), 2);
    assert!(
        err(&output).starts_with("wisp: main's .wisp/flow.toml does not parse"),
        "{}",
        err(&output)
    );

    let unpushed = Repo::new("nomain");
    unpushed.write("docs/a.md", "a\n");
    unpushed.commit("base");
    let output = unpushed.wisp(&["flow", "classify"]);
    assert_eq!(code(&output), 2);
    assert!(err(&output).contains("origin/main"), "{}", err(&output));
}

#[test]
fn the_working_tree_counts_untracked_and_deleted_files_and_leaves_its_index_alone() {
    let repo = repo("worktree", Some(TABLE));
    fs::remove_file(repo.work.join("docs/a.md")).unwrap();
    fs::create_dir_all(repo.work.join("unlisted")).unwrap();
    fs::write(repo.work.join("unlisted/new.txt"), "new\n").unwrap();
    let index = repo.work.join(".git/index");
    let before = fs::read(&index).unwrap();
    let output = repo.wisp(&["flow", "classify"]);
    assert_eq!(code(&output), 0, "{}", err(&output));
    assert_eq!(fs::read(&index).unwrap(), before);
    let text = out(&output);
    assert!(
        text.starts_with(&format!(
            "{CAREFUL}\n  unlisted/new.txt (no rule names it)\n"
        )),
        "{text}"
    );
    repo.git(&["add", "-A"]);
    assert_eq!(printed_tree(&text), repo.git(&["write-tree"]));
}

#[test]
fn a_branch_that_weakens_its_own_table_is_classed_by_mains() {
    let repo = repo("weaken", Some(TABLE));
    repo.write(
        ".wisp/flow.toml",
        "[[review.class]]\nname = \"careful\"\nreviews = 1\n",
    );
    repo.write("tools/run.sh", "echo changed\n");
    let expected = format!("{CAREFUL}\n  .wisp/flow.toml\n  tools/run.sh\n");
    let working = repo.wisp(&["flow", "classify"]);
    assert_eq!(code(&working), 0, "{}", err(&working));
    assert!(out(&working).starts_with(&expected), "{}", out(&working));
    repo.commit("weaken");
    let committed = repo.wisp(&[
        "flow",
        "classify",
        "--head",
        "HEAD",
        "--base",
        "origin/main",
    ]);
    assert_eq!(code(&committed), 0, "{}", err(&committed));
    assert!(
        out(&committed).starts_with(&expected),
        "{}",
        out(&committed)
    );
    let main = repo.git(&["rev-parse", "origin/main"]);
    repo.git(&["checkout", "-q", "-b", "side", &main]);
    repo.write("tools/other.sh", "echo other\n");
    repo.commit("other");
    repo.git(&["push", "origin", "side:main"]);
    repo.write("docs/a.md", "side edit\n");
    let side = repo.commit("side edit");
    repo.git(&["checkout", "-q", "main"]);
    let elsewhere = repo.wisp(&["flow", "classify", "--head", &side]);
    assert_eq!(code(&elsewhere), 0, "{}", err(&elsewhere));
    assert!(
        out(&elsewhere).starts_with(&format!("{NORMAL}\n  docs/a.md\n  tree ")),
        "{}",
        out(&elsewhere)
    );
}
