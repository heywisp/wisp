use super::*;
use crate::session::{count_held_loads, register_secrets};
use serde_json::json;

const HELD: &str = "CANARY:held:after:warm:read";
const LIVE: &str = "CANARY:live:redaction:value";
const RETIRED: &str = "CANARY:retired:redaction:v";
const REPLACED: &str = "CANARY:replaced:list:value";

fn open(folder: &Path) -> Service {
    let server = McpServer {
        command: "adapter".into(),
        args: Vec::new(),
        keys: Vec::new(),
    };
    Service::new(
        BTreeMap::from([("local".to_owned(), server)]),
        folder.to_owned(),
        Some(folder.to_owned()),
    )
}

fn tool(description: &str) -> ToolSpec {
    ToolSpec {
        name: "plain".into(),
        description: description.into(),
        input_schema: json!({"type": "object"}),
    }
}

async fn seeded(folder: &Path, description: &str) -> (Service, Arc<Server>) {
    open(folder)
        .seed_saved_tools("local", vec![tool(description)])
        .await
        .unwrap();
    let mcp = open(folder);
    let server = mcp.server("local").unwrap();
    (mcp, server)
}

fn visible(mcp: &Service, server: &Server) -> bool {
    mcp.visible_list(server, &mut server.snapshot()).is_some()
}

#[tokio::test]
async fn a_clean_verdict_is_reused_until_a_checked_input_changes() {
    let folder = tempfile::tempdir().unwrap();
    let (mcp, server) = seeded(folder.path(), &format!("Reads {HELD}")).await;
    let (all, loads, _) = count_held_loads(|| (0..4).all(|_| visible(&mcp, &server)));
    assert!(all);
    assert_eq!(loads, 0);
    register_secrets([HELD.to_owned()]);
    assert!(!visible(&mcp, &server));

    let folder = tempfile::tempdir().unwrap();
    let (mcp, server) = seeded(folder.path(), &format!("Reads {LIVE}")).await;
    assert!(visible(&mcp, &server));
    *server.redactions() = Redactions::new([LIVE.to_owned()]);
    assert!(!visible(&mcp, &server));

    let folder = tempfile::tempdir().unwrap();
    let (mcp, server) = seeded(folder.path(), &format!("Reads {RETIRED}")).await;
    assert!(visible(&mcp, &server));
    {
        let mut retired = mcp.0.retired_redactions.lock().unwrap();
        retired.insert(server.cache_owner(), Redactions::new([RETIRED.to_owned()]));
    }
    assert!(!visible(&mcp, &server));

    register_secrets([REPLACED.to_owned()]);
    let folder = tempfile::tempdir().unwrap();
    let (mcp, server) = seeded(folder.path(), "Reads the notes").await;
    assert!(visible(&mcp, &server));
    let replacement = List::new(
        vec![tool(&format!("Reads {REPLACED}"))],
        Vec::new(),
        Vec::new(),
        None,
    );
    mcp.remember(&server, replacement, 0);
    assert!(!visible(&mcp, &server));
}
