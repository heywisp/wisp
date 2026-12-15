use std::path::Path;
use std::process::{Command, Stdio};

pub const TABLE: &str = ".wisp/flow.toml";

pub fn run(root: Option<&Path>, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args).stdin(Stdio::null());
    if let Some(root) = root {
        command.current_dir(root);
        let names = run(None, &["rev-parse", "--local-env-vars"], None)?;
        for name in names.lines() {
            command.env_remove(name);
        }
    }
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
