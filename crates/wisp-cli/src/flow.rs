use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use clap::Subcommand;
use wisp_core::flow::{Record, Table};
use wisp_core::models::ModelTable;

const MAIN_TABLE: &str = ".wisp/flow.toml";

const MAIN: &str = "refs/remotes/origin/main";

#[cfg_attr(test, derive(Debug))]
#[derive(Subcommand)]
pub(super) enum FlowCommand {
    #[command(about = "Say what review a change needs, and check a review record against it")]
    Classify {
        #[arg(
            long,
            value_name = "REV",
            help = "The commit the change sits on (default: where the head left origin/main)"
        )]
        base: Option<String>,
        #[arg(
            long,
            value_name = "REV",
            help = "The commit holding the change (default: the working tree)"
        )]
        head: Option<String>,
        #[arg(
            long,
            value_name = "FILE",
            help = "Check this review record against the change"
        )]
        reviews: Option<PathBuf>,
    },
}

pub(super) fn run(command: &FlowCommand) -> ExitCode {
    let FlowCommand::Classify {
        base,
        head,
        reviews,
    } = command;
    match classify(base.as_deref(), head.as_deref(), reviews.as_deref()) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("wisp: {message}");
            ExitCode::from(2)
        }
    }
}

fn classify(
    base: Option<&str>,
    head: Option<&str>,
    reviews: Option<&Path>,
) -> Result<ExitCode, String> {
    let base = match base {
        Some(rev) => git(
            &["rev-parse", "--verify", &format!("{rev}^{{commit}}")],
            None,
        )?,
        None => git(&["merge-base", head.unwrap_or("HEAD"), MAIN], None)?,
    };
    let tree = tree_of(head)?;
    let table = policy()?;
    let paths = changed(&base, &tree)?;
    let need = table.classify(&paths);
    let Some(file) = reviews else {
        println!("{}\n  tree {tree}", need.describe());
        return Ok(ExitCode::SUCCESS);
    };
    let record = record(file)?;
    let models = ModelTable::shipped().map_err(|error| error.to_string())?;
    match need.check(&record, &base, &tree, &models) {
        Ok(line) => {
            println!("{line}");
            Ok(ExitCode::SUCCESS)
        }
        Err(line) => {
            println!("{line}");
            Ok(ExitCode::FAILURE)
        }
    }
}

fn git(args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args).stdin(Stdio::null());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command
        .output()
        .map_err(|error| format!("git did not run: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| format!("git {} printed text that is not UTF-8", args.join(" ")))?;
    Ok(text.trim_end_matches('\n').to_owned())
}

fn tree_of(head: Option<&str>) -> Result<String, String> {
    if let Some(rev) = head {
        return git(&["rev-parse", "--verify", &format!("{rev}^{{tree}}")], None);
    }
    let scratch = tempfile::tempdir().map_err(|error| format!("no scratch folder: {error}"))?;
    let index = scratch.path().join("index");
    git(&["read-tree", "HEAD"], Some(&index))?;
    git(&["add", "-A"], Some(&index))?;
    git(&["write-tree"], Some(&index))
}

fn changed(base: &str, tree: &str) -> Result<Vec<String>, String> {
    let names = git(
        &[
            "diff",
            "--no-renames",
            "--no-relative",
            "--name-only",
            "-z",
            base,
            tree,
        ],
        None,
    )?;
    Ok(names
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect())
}

fn policy() -> Result<Table, String> {
    git(
        &["rev-parse", "--verify", &format!("{MAIN}^{{commit}}")],
        None,
    )?;
    let listed = git(
        &[
            "ls-tree",
            "--full-tree",
            "--name-only",
            MAIN,
            "--",
            MAIN_TABLE,
        ],
        None,
    )?;
    if listed.is_empty() {
        return Ok(Table::builtin());
    }
    let text = git(&["show", &format!("{MAIN}:{MAIN_TABLE}")], None)?;
    Table::parse(&text).map_err(|error| format!("main's {MAIN_TABLE} does not parse: {error}"))
}

fn record(file: &Path) -> Result<Record, String> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("the review record cannot be read: {error}"))?;
    Record::parse(&text).map_err(|error| format!("the review record does not parse: {error}"))
}
