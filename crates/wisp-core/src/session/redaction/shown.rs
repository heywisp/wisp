use wisp_protocol::agents::AgentEntry;
use wisp_protocol::opening::{
    AccountFacts, ModelFacts, Said, SearchForms, SearchPair, StartNote, StartPick, Who,
};
use wisp_protocol::plugin::{CommandBusy, Setting};
use wisp_protocol::settings::{
    AppliedChange, EffortVariant, FileState, SettingsSnapshot, scrubbed_with,
};
use wisp_protocol::{Continued, HistoryChange, NextTurn, Now, Opening, StartSaid, Warmth};

use super::{Content, Mask, Model, Scrub};
use crate::session::RedactionKind;

impl Content for SettingsSnapshot {
    fn redact(&mut self, redactions: &Scrub<'_>) {
        *self = scrubbed_with(self, |name| {
            redactions.held.has_match(name, RedactionKind::Held)
        });
        self.file.redact(redactions);
        for account in &mut self.endpoints {
            account.unavailable.redact(redactions);
        }
        for plugin in &mut self.plugins {
            plugin.summary.redact(redactions);
            plugin.problems.redact(redactions);
            for tool in &mut plugin.tools {
                tool.unavailable.redact(redactions);
            }
            for command in &mut plugin.commands {
                command.summary.redact(redactions);
                if let CommandBusy::BetweenTurns { hint } = &mut command.busy {
                    hint.redact(redactions);
                }
            }
            for slot in &mut plugin.slots {
                slot.title.redact(redactions);
            }
            for setting in &mut plugin.settings {
                if let Setting::Row(row) = setting {
                    row.label.redact(redactions);
                    row.help.redact(redactions);
                }
            }
        }
    }

    fn withhold(&mut self, _mask: Mask) {}
}

content!(FileState, redactions, {
    Self::Ok { path_display } => [path_display],
    Self::Broken { line: _, reason } => [reason],
    Self::Missing | Self::Other(_) => [],
});

content!(AppliedChange, redactions, {
    Self { target: _, value: _, layer: _, when: _, cache: _, next_cache_ttl: _, consequence: _,
        saved, overridden: _, warnings } => [saved, warnings],
});

content!(Opening, redactions, {
    Self { version: _, provider: _, model, effort: _, cache_ttl: _, credential: _, host: _, log: _, home: _,
        cwd: _, endpoint: _, models, on_accounts, write_multipliers: _, next, max_tokens: _, endpoint_name,
        endpoints, endpoint_note, resume_refused: _, instructions: _, search, resumed: _, claude_usage: _,
        start_pick, card: _, start,
    } => [model, models, on_accounts, next, endpoint_name, endpoints, endpoint_note, search, start_pick, start] models [model],
});

content!(StartSaid, redactions, {
    Self { warnings, note, continued } => [warnings, note, continued],
});

content!(Continued, redactions, {
    Self { reason, from: _, quote: _ } => [reason],
});

content!(StartNote, redactions, {
    Self::SignIn(name) => [name],
    Self::Said(said) => [said],
});

content!(StartPick, redactions, {
    Self { query, head } => [head] {
        if redactions.held.has_match(query, RedactionKind::Held) { query.clear(); }
    },
});

content!(Who, redactions, {
    Self::Account(name, _) | Self::Words(name) => [name],
});

content!(Said, redactions, {
    Self::SignInExpired(who) | Self::SignedOut(who) | Self::CantBeRead(who) => [who],
    Self::KeyMissing(who, key) => [who, key],
    Self::RanOn(who, model) => [who, model] models [model],
    Self::Is(who, text) | Self::Lacks(who, text) | Self::State(who, text) => [who, text],
    Self::StartsOn(who, model, intended) => [who, model, intended] models [model],
    Self::Text(text) => [text],
});

content!(SearchForms, redactions, {
    Self { requested: _, chat_only: _, pairs, refused, kept } => [pairs, refused] {
        if let Some((endpoint, model, _)) = kept {
            endpoint.redact(redactions);
            model.redact(redactions);
        }
    },
});

content!(SearchPair, redactions, {
    Self { endpoint, model, form: _ } => [endpoint, model] models [model],
});

content!(ModelFacts, redactions, {
    Self { provider: _, shipped: _, id, listed: _, rates: _, caps: _, image_tier: _, variant }
        => [id, variant] models [id],
});

content!(EffortVariant, redactions, {
    Self { family, effort: _ } => [family] models [family],
});

content!(AccountFacts, redactions, {
    Self { account, model, rates: _, max_output: _ } => [account, model] models [model],
});

content!(Now, redactions, {
    Self { endpoint, model, effort: _, cache_ttl: _, next, endpoints } => [endpoint, model, next, endpoints] models [model],
});

content!(NextTurn, redactions, {
    Self { endpoint, model, effort: _, cache_ttl: _ } => [endpoint, model] models [model],
});

content!(AgentEntry, redactions, {
    Self { path: _, name: _, session_id: _, parent: _, preset: _, model, effort: _, cache_ttl: _, depth: _,
        state: _, activity: _, spent_usd: _, plan_usd: _, billing: _, lower_bound: _, accounts: _, checklist: _,
        last_report: _, cwd: _, running_ms: _, since_ms: _, context: _, keep_warm: _, endpoint, provider: _,
        priced: _, preset_change: _,
    } => [model, endpoint] models [model],
});

content!(Warmth, redactions, {
    Self::Warm | Self::MayHaveExpired | Self::OtherEffort { effort: _ } | Self::PrefixChanged => [],
    Self::OtherEndpoint { name } => [name],
    Self::OtherModel { model } => [model] models [model],
});

content!(HistoryChange, redactions, {
    Self::SearchesAsText { thinking_cut: _ } | Self::ThinkingRefused => [],
    Self::AgentStartedFresh => [],
    Self::ThinkingDropped { count: _, reason } => [reason],
    Self::AttachmentsAsNotes { model, images: _, files: _ } => [model] models [model],
});
