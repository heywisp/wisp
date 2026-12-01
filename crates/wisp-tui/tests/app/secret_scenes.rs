use wisp_protocol::{
    AgentEvent, BlockKind, Ends, ExitStatus, OutputKind, SecretRequestEnd, StopReason, ToolAction,
    ToolOutcome, Verbs,
};
use wisp_render::theme::Mode;
use wisp_render::theme::glyphs::GlyphSet;

use super::typed_scenes::background;
use super::{Look, Stage, completed, cost, ended, snapshot, staged, te, truecolor};
use crate::Drive;
use crate::agents::main_spent;
use crate::events::{Requested, tool_requested};

const ROWS: u16 = 30;
const PROCESS: u32 = 3;
const CALL: &str = "ask";
const LOGIN: &str = "./fake-login --user demo --region test";

fn asked_for_a_token() -> AgentEvent {
    tool_requested(Requested {
        step: 2,
        block: 0,
        call_id: CALL.to_owned(),
        tool: "ask_secret".to_owned(),
        action: ToolAction::Other {
            name: "ask_secret".to_owned(),
        },
        verbs: Some(Verbs {
            doing: "Asking for".to_owned(),
            done: "Asked for".to_owned(),
            failed: "couldn't ask".to_owned(),
        }),
        target: "demo token".to_owned(),
        output: OutputKind::None,
        ..Requested::default()
    })
}

fn secret_box() -> AgentEvent {
    AgentEvent::SecretRequested {
        call_id: CALL.to_owned(),
        id: Some(PROCESS),
        destination: None,
        asked_by: None,
        name: "demo token".to_owned(),
        reason: "Placeholder reason: the fake login asks for a demo token.".to_owned(),
        show: Ends { start: 0, end: 0 },
    }
}

fn build() -> Vec<AgentEvent> {
    vec![
        te::step(3),
        te::block(0),
        te::requested(3, 0, "build", "./fake-build"),
        te::started("build"),
    ]
}

async fn all(s: &Stage, events: Vec<AgentEvent>) {
    for event in events {
        s.event(event).await;
    }
}

async fn secret_box_through_its_screens(s: Stage) {
    s.send("Sign in to the demo service").await;
    background(&s, 0, ("login", PROCESS, LOGIN), true, None).await;
    s.event(te::step_ended(1, 0.002)).await;
    s.event(te::step(2)).await;
    s.event(AgentEvent::BlockStarted {
        index: 0,
        kind: BlockKind::ToolUse {
            writing: None,
            name: "ask_secret".to_owned(),
        },
    })
    .await;
    s.event(asked_for_a_token()).await;
    s.event(te::started(CALL)).await;
    s.event(secret_box()).await;
    s.event(te::finished(
        CALL,
        ToolOutcome::Completed {
            is_error: false,
            exit: None,
        },
        "",
        0,
        20,
    ))
    .await;
    s.event(main_spent((0.004, Some(0.0), false), &[])).await;
    s.event(te::step_ended(2, 0.002)).await;
    all(&s, build()).await;
    s.wait(4_000).await.shot("running");
    s.status("running");
    s.event(te::finished(
        "build",
        ToolOutcome::Completed {
            is_error: false,
            exit: Some(ExitStatus::Code { code: 0 }),
        },
        "",
        0,
        6_000,
    ))
    .await;
    s.event(te::step_ended(3, 0.0)).await;
    s.event(ended(
        completed(StopReason::EndTurn, true, Some(cost(0.004, 0.004, false))),
        41_000,
    ))
    .await;
    s.wait(41_000).await;
    s.input(wisp_tui::term::Input::Paste("demo-token-12".to_owned()));
    s.wait(100).await.shot("after the turn");
    s.status("after the turn");
    s.event(AgentEvent::SecretRequestClosed {
        call_id: CALL.to_owned(),
        how: SecretRequestEnd::NotTyped,
    })
    .await;
    s.wait(300).await.shot("not typed");
    s.status("not typed");
}

fn looks() -> Vec<Look> {
    [GlyphSet::Unicode, GlyphSet::Ascii]
        .into_iter()
        .flat_map(|glyphs| {
            [40, 80, 120].map(|width| Look {
                rows: ROWS,
                ..truecolor(Mode::Dark, glyphs, width)
            })
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_secret_box_running_idle_and_not_typed_at_40_80_and_120_columns() {
    for look in looks() {
        snapshot(
            "secret-box",
            look,
            &staged(look, secret_box_through_its_screens).await,
        );
    }
}
