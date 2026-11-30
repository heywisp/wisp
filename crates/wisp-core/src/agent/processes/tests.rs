use wisp_plugin_api::host::JobEnd;

use super::*;
use crate::session::{REDACTED, register_secrets};

#[test]
fn restart_lines_mask_a_secret_held_after_the_lost_job_was_recorded() {
    let secret = "CANARYLateRestartLineSecret";
    let restarted = Restarted {
        ended: vec![LostJob {
            id: 4,
            target: Some(format!("run {secret}")),
            end: JobEnd::Failed(format!("could not wait for {secret}")),
        }],
        ..Restarted::default()
    };
    let processes = Processes::default();
    assert!(restarted.lines(&processes)[0].contains(secret));
    register_secrets([secret.to_owned()]);
    let masked = restarted.lines(&processes).join("\n");
    assert!(!masked.contains(secret), "{masked}");
    assert_eq!(masked.matches(REDACTED).count(), 2, "{masked}");
    let mut items = restarted.items(&processes);
    crate::plugin::host::scrub_items(&mut items);
    let notice = format!(
        "<processes>\n{}\n</processes>",
        items
            .iter()
            .filter_map(item_line)
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(carries_restart_lines(
        Some(&notice),
        &restarted.lines(&processes)
    ));
}
